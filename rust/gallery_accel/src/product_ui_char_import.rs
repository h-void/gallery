//! Character tag-import jobs and optional idle background import worker.

use super::*;

// ---------------------------------------------------------------------------
// Character import (manual jobs + optional idle worker)
// ---------------------------------------------------------------------------

pub(super) fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

pub(super) fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

/// Optional per-character cap for auto `tag_single` refs. **0 = unlimited** (default).
/// Multi-artist libraries need many refs per character for different styles — do not
/// force a low seed like 3.
pub(super) fn import_max_refs_per_character() -> i64 {
    env_i64("CHARACTER_IMPORT_MAX_REFERENCES_PER_CHARACTER", 0)
}

/// Optional per-tag *per job* pacing. **0 = unlimited** (default).
/// Idle ticks may pass a positive value only to bound one background slice.
pub(super) fn import_limit_per_tag_default() -> i64 {
    env_i64("CHARACTER_IMPORT_LIMIT_PER_TAG", 0)
}

/// Max candidates considered in one job (I/O safety), not a lifetime character cap.
pub(super) fn import_job_candidate_limit() -> i64 {
    env_i64("CHARACTER_IMPORT_JOB_CANDIDATE_LIMIT", 2000).clamp(50, 20_000)
}

pub(super) fn character_recognition_enabled() -> bool {
    env_bool("CHARACTER_RECOGNITION_ENABLED", true)
}

pub(super) fn character_import_idle_enabled() -> bool {
    env_bool("CHARACTER_IMPORT_IDLE_ENABLED", false)
}

#[derive(Clone)]
pub(super) struct ImportJob {
    value: Value,
}

pub(super) struct ImportJobRunGuard<'a> {
    conn: &'a Connection,
    job_id: String,
    changed: bool,
}

impl Drop for ImportJobRunGuard<'_> {
    fn drop(&mut self) {
        // The runner is finished, so its cancel flag has no reader left. Taken
        // in its own scope, before the slot lock, to keep the lock order.
        {
            let registry = cancelled_import_job_ids();
            let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.job_id);
        }
        {
            let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = guard.as_mut().filter(|job| {
                job.value.get("job_id").and_then(Value::as_str) == Some(self.job_id.as_str())
            }) {
                if let Some(obj) = job.value.as_object_mut() {
                    if matches!(
                        obj.get("status").and_then(Value::as_str),
                        Some("pending" | "running")
                    ) {
                        let error = "character import failed before completion";
                        obj.insert("status".into(), json!("failed"));
                        obj.insert("failed".into(), json!(1));
                        obj.insert("failures".into(), json!([{ "error": error }]));
                        obj.insert("first_failure_reason".into(), json!(error));
                        obj.insert("finished_at".into(), json!(now()));
                        obj.insert("busy".into(), json!(false));
                        obj.insert("ok".into(), json!(false));
                    }
                }
            }
        }
        if self.changed {
            let _ = rebuild_character_index(self.conn);
        }
    }
}

pub(super) fn import_job_slot() -> &'static Mutex<Option<ImportJob>> {
    static SLOT: OnceLock<Mutex<Option<ImportJob>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Job ids whose cancel was requested, kept outside the job slot.
///
/// The runner reads `cancel_requested(job_id)` against the slot, but a cancel
/// frees the slot (status leaves `pending`/`running`), so a job started right
/// after it replaces the entry and the still-running runner could no longer see
/// its own flag — it kept indexing in parallel with the new job. The id stays
/// here until that runner drops its guard.
pub(super) fn cancelled_import_job_ids() -> &'static Mutex<HashSet<String>> {
    static SLOT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) fn idle_import_job() -> Value {
    json!({
        "job_id": "",
        "status": "idle",
        "scope": "",
        "total": 0,
        "processed": 0,
        "added": 0,
        "added_references": 0,
        "skipped_existing": 0,
        "skipped_low_similarity": 0,
        "skipped_duplicate": 0,
        "skipped_max_references": 0,
        "failed": 0,
        "current_tag": "",
        "failures": [],
        "first_failure_reason": "",
        "characters": {},
        "references": [],
        "imported_character_ids": [],
        "created_at": null,
        "started_at": null,
        "finished_at": null,
        "cancel_requested": false,
        "busy": false,
    })
}

pub fn get_character_import_job() -> Value {
    let guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(job) => job.value.clone(),
        None => idle_import_job(),
    }
}

pub(super) fn import_job_busy() -> bool {
    let guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    import_job_status_is_active(guard.as_ref())
}

/// Atomically claim the single import-job slot. Returns the busy payload when a
/// job is already pending/running, so check-then-start can never race into two
/// concurrent imports.
pub(super) fn claim_import_job_or_busy(job: Value) -> Option<Value> {
    let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if import_job_status_is_active(guard.as_ref()) {
        let mut busy = guard
            .as_ref()
            .map(|j| j.value.clone())
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = busy.as_object_mut() {
            obj.insert("busy".into(), json!(true));
        }
        return Some(busy);
    }
    *guard = Some(ImportJob { value: job });
    None
}

pub(super) fn import_job_status_is_active(job: Option<&ImportJob>) -> bool {
    matches!(
        job.and_then(|j| j.value.get("status"))
            .and_then(|v| v.as_str()),
        Some("pending" | "running")
    )
}

pub fn cancel_character_import_job(job_id: &str) -> Value {
    // Recorded before the slot lock, and in its own scope, so the two mutexes
    // are always taken in the same order as `cancel_requested`.
    {
        let registry = cancelled_import_job_ids();
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(job_id.to_string());
    }
    let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = guard.as_mut() {
        if job.value.get("job_id").and_then(|v| v.as_str()) == Some(job_id) {
            if let Some(obj) = job.value.as_object_mut() {
                obj.insert("cancel_requested".into(), json!(true));
                let status = obj
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if status == "pending" || status == "running" {
                    obj.insert("status".into(), json!("cancelled"));
                    obj.insert("finished_at".into(), json!(now()));
                    obj.insert("busy".into(), json!(false));
                }
            }
            return job.value.clone();
        }
    }
    // Nothing matched: do not leave a permanent flag behind for an id that was
    // never cancelled.
    {
        let registry = cancelled_import_job_ids();
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(job_id);
    }
    json!({"ok": false, "error": "job_not_found", "job_id": job_id})
}

pub(super) fn cancel_requested(job_id: &str) -> bool {
    // Registry first, and in its own scope: `cancel_character_import_job` takes
    // the same two locks in the same order, so this cannot invert.
    let recorded = {
        let registry = cancelled_import_job_ids();
        let guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains(job_id)
    };
    if recorded {
        return true;
    }
    let guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .filter(|j| j.value.get("job_id").and_then(|v| v.as_str()) == Some(job_id))
        .and_then(|j| j.value.get("cancel_requested").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// Remove historical fake tag_single rows (dim=1, 4-byte all-zero blob).
/// Manual/confirmed references are never touched.
pub fn purge_pseudo_tag_single_references(conn: &Connection) -> Result<i64> {
    let n = conn.execute(
        "DELETE FROM character_references
         WHERE source_type='tag_single'
           AND embedding_dim=1
           AND length(embedding)=4
           AND embedding = x'00000000'",
        [],
    )?;
    Ok(n as i64)
}

/// Validate + insert a tag_single reference with real embedding metadata.
pub(crate) fn insert_tag_single_reference(
    conn: &Connection,
    character_id: i64,
    item_id: i64,
    embedding: &[f32],
) -> Result<()> {
    let blob = crate::character_ccip::pack_embedding_blob(embedding)?;
    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM as i64;
    conn.execute(
        "INSERT INTO character_references
         (character_id, embedding, embedding_dim, source_type, item_id, created_at,
          embedding_model_repo_id, embedding_model_variant, embedding_model_file, embedding_updated_at)
         VALUES (?, ?, ?, 'tag_single', ?, ?, ?, ?, ?, ?)",
        params![
            character_id,
            blob,
            dim,
            item_id,
            now(),
            repo,
            variant,
            file,
            now()
        ],
    )?;
    Ok(())
}

pub(super) fn fake_import_embedding_enabled() -> bool {
    // Test-only escape hatch when ONNX model is not available.
    // Atomic flag avoids cross-test races on process env vars.
    if FAKE_EMBEDDING_FOR_TESTS.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    env_bool("CHARACTER_IMPORT_FAKE_EMBEDDING", false)
}

pub(super) static FAKE_EMBEDDING_FOR_TESTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) fn fake_embedding_for_item(item_id: i64) -> Vec<f32> {
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM;
    let mut v = vec![0.0f32; dim];
    // Deterministic non-zero unit-ish vector from item id.
    let idx = (item_id.unsigned_abs() as usize) % dim;
    v[idx] = 1.0;
    if idx + 1 < dim {
        v[idx + 1] = 0.25;
    }
    v
}

pub(super) fn embed_for_import_with_roots(
    roots: &crate::media_roots::MediaRoots,
    item_id: i64,
    file_path: &str,
    media_type: &str,
) -> Result<Vec<f32>> {
    if fake_import_embedding_enabled() {
        return Ok(fake_embedding_for_item(item_id));
    }
    crate::character_ccip::embed_candidate_with_roots(roots, item_id, file_path, media_type)
}

pub(super) fn character_tag_single_count(conn: &Connection, character_id: i64) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM character_references
         WHERE character_id=? AND source_type='tag_single'",
        params![character_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// Remove auto tag_single refs whose character name is no longer a tag on the item.
pub fn cleanup_stale_tag_single_references(conn: &Connection, limit: i64) -> Result<i64> {
    let limit = if limit > 0 { limit.min(200) } else { 50 };
    // SQLite: character name must appear among item's current tags.
    let ids: Vec<i64> = conn
        .prepare(
            "SELECT cr.id
             FROM character_references cr
             JOIN characters c ON c.id = cr.character_id
             LEFT JOIN items i ON i.id = cr.item_id
             WHERE cr.source_type = 'tag_single'
               AND (
                 cr.item_id IS NULL
                 OR i.id IS NULL
                 OR i.missing = 1
                 OR NOT EXISTS (
                   SELECT 1 FROM item_tags it
                   JOIN tags t ON t.id = it.tag_id
                   WHERE it.item_id = cr.item_id AND t.name = c.name
                 )
               )
             LIMIT ?",
        )?
        .query_map(params![limit], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let mut deleted = 0i64;
    {
        let mut stmt = tx.prepare_cached("DELETE FROM character_references WHERE id=?")?;
        for id in ids {
            deleted += stmt.execute(params![id])? as i64;
        }
    }
    tx.commit()?;
    Ok(deleted)
}

/// Import single-tag items into the character library.
///
/// Policy (product):
/// - **No default lifetime cap** on refs per character — different artists/styles need many.
/// - `unreferenced_only` (default true): skip items already linked to any character.
/// - Optional `max_references_per_character` / `limit_per_tag` only when explicitly set > 0.
/// - `source_type=tag_single` so cleanup can distinguish auto vs manual refs.
/// - One job still has a candidate scan limit (I/O safety), not a character library size limit.
pub fn start_character_import_job(conn: &Connection, body: &Value) -> Result<Value> {
    start_character_import_job_with_roots(conn, &crate::media_roots::env_media_roots(), body)
}

pub fn start_character_import_job_with_roots(
    conn: &Connection,
    roots: &crate::media_roots::MediaRoots,
    body: &Value,
) -> Result<Value> {
    start_character_import_job_with_index_changes(conn, roots, body, false)
}

/// Claim the import job slot synchronously and run the import on a dedicated
/// background thread with its own writable SQLite connection so the HTTP start
/// request returns immediately (`status = "running"`) instead of blocking past
/// browser timeouts or holding a request-pool connection during ONNX inference.
pub fn spawn_character_import_job_with_roots(
    db_path: std::path::PathBuf,
    roots: crate::media_roots::MediaRoots,
    body: Value,
) -> Result<Value> {
    if !character_recognition_enabled() {
        return Ok(json!({
            "job_id": "",
            "status": "skipped",
            "reason": "character_recognition_disabled",
            "busy": false,
            "added": 0,
            "added_references": 0,
        }));
    }
    let job = build_initial_import_job(&body);
    if let Some(busy) = claim_import_job_or_busy(job.clone()) {
        return Ok(busy);
    }
    let job_id = job
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let worker_job = job.clone();
    let worker_job_id = job_id.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("character-import-job".into())
        .spawn(move || match crate::db::open_writable_db(&db_path) {
            Ok(conn) => {
                if let Err(err) =
                    run_claimed_character_import_job(&conn, &roots, &body, worker_job, false)
                {
                    log_error!("character import job {worker_job_id} failed: {err:#}");
                }
            }
            Err(err) => {
                log_error!("character import job {worker_job_id} open db failed: {err:#}");
                mark_import_job_failed(&worker_job_id, &err.to_string());
            }
        })
    {
        mark_import_job_failed(&job_id, &err.to_string());
        return Err(err.into());
    }
    Ok(job)
}

pub(super) fn mark_import_job_failed(job_id: &str, reason: &str) {
    let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard
        .as_mut()
        .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(job_id))
    {
        if let Some(obj) = slot.value.as_object_mut() {
            obj.insert("status".into(), json!("failed"));
            obj.insert("failed".into(), json!(1));
            obj.insert("failures".into(), json!([{"error": reason}]));
            obj.insert("first_failure_reason".into(), json!(reason));
            obj.insert("finished_at".into(), json!(now()));
            obj.insert("busy".into(), json!(false));
            obj.insert("ok".into(), json!(false));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn sync_import_job_progress(
    job_id: &str,
    total: i64,
    processed: i64,
    added: i64,
    skipped_existing: i64,
    skipped_low_similarity: i64,
    skipped_duplicate: i64,
    skipped_max: i64,
    failed: i64,
    current_tag: &str,
    failures: &[Value],
    imported_character_ids: &[i64],
) {
    let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard
        .as_mut()
        .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(job_id))
    {
        if let Some(obj) = slot.value.as_object_mut() {
            obj.insert("total".into(), json!(total.max(processed)));
            obj.insert("processed".into(), json!(processed));
            obj.insert("added".into(), json!(added));
            obj.insert("added_references".into(), json!(added));
            obj.insert("skipped_existing".into(), json!(skipped_existing));
            obj.insert(
                "skipped_low_similarity".into(),
                json!(skipped_low_similarity),
            );
            obj.insert("skipped_duplicate".into(), json!(skipped_duplicate));
            obj.insert("skipped_max_references".into(), json!(skipped_max));
            obj.insert("failed".into(), json!(failed));
            obj.insert("current_tag".into(), json!(current_tag));
            obj.insert("failures".into(), json!(failures));
            if let Some(first) = failures.first() {
                obj.insert(
                    "first_failure_reason".into(),
                    first.get("error").cloned().unwrap_or_else(|| json!("")),
                );
            }
            obj.insert(
                "imported_character_ids".into(),
                json!(imported_character_ids),
            );
        }
    }
}

pub(super) fn ensure_character_id_for_tag(
    conn: &Connection,
    cached_id: &mut Option<i64>,
    tag_name: &str,
) -> Result<i64> {
    if let Some(id) = *cached_id {
        return Ok(id);
    }
    conn.execute(
        "INSERT OR IGNORE INTO characters (name) VALUES (?)",
        params![tag_name],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM characters WHERE name=?",
        params![tag_name],
        |r| r.get(0),
    )?;
    *cached_id = Some(id);
    Ok(id)
}

pub(super) fn build_initial_import_job(body: &Value) -> Value {
    let job_id = format!("{:x}", (now() * 1000.0) as u64);
    let artist_id = body.get("artist_id").and_then(|v| v.as_i64());
    let tag_ids: Vec<i64> = body
        .get("tag_ids")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        .unwrap_or_default();
    let tag_names: Vec<String> = body
        .get("tag_names")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let limit_per_tag = body
        .get("limit_per_tag")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(import_limit_per_tag_default)
        .max(0);
    let unreferenced_only = body
        .get("unreferenced_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let hard_max = body
        .get("max_references_per_character")
        .and_then(|v| v.as_i64())
        .or_else(|| {
            body.get("seed_references_per_character")
                .and_then(|v| v.as_i64())
        })
        .unwrap_or_else(import_max_refs_per_character)
        .max(0);
    let candidate_limit = body
        .get("candidate_limit")
        .and_then(|v| v.as_i64())
        .filter(|v| *v > 0)
        .unwrap_or_else(import_job_candidate_limit)
        .clamp(50, 20_000);

    let scope = if !tag_ids.is_empty() || !tag_names.is_empty() {
        "tag"
    } else if artist_id.is_some() {
        "artist"
    } else {
        "all"
    };

    json!({
        "job_id": job_id,
        "status": "running",
        "scope": scope,
        "total": 0,
        "processed": 0,
        "added": 0,
        "added_references": 0,
        "skipped_existing": 0,
        "skipped_low_similarity": 0,
        "skipped_duplicate": 0,
        "skipped_max_references": 0,
        "failed": 0,
        "current_tag": "",
        "failures": [],
        "first_failure_reason": "",
        "characters": {},
        "references": [],
        "imported_character_ids": [],
        "created_at": now(),
        "started_at": now(),
        "finished_at": null,
        "cancel_requested": false,
        "busy": false,
        "limit_per_tag": limit_per_tag,
        "unreferenced_only": unreferenced_only,
        "max_references_per_character": hard_max,
        "candidate_limit": candidate_limit,
    })
}

pub(super) fn start_character_import_job_with_index_changes(
    conn: &Connection,
    roots: &crate::media_roots::MediaRoots,
    body: &Value,
    prior_index_changes: bool,
) -> Result<Value> {
    if !character_recognition_enabled() {
        return Ok(json!({
            "job_id": "",
            "status": "skipped",
            "reason": "character_recognition_disabled",
            "busy": false,
            "added": 0,
            "added_references": 0,
        }));
    }
    let job = build_initial_import_job(body);
    if let Some(busy) = claim_import_job_or_busy(job.clone()) {
        return Ok(busy);
    }
    run_claimed_character_import_job(conn, roots, body, job, prior_index_changes)
}

pub(super) fn run_claimed_character_import_job(
    conn: &Connection,
    roots: &crate::media_roots::MediaRoots,
    body: &Value,
    mut job: Value,
    prior_index_changes: bool,
) -> Result<Value> {
    let job_id = job
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let artist_id = body.get("artist_id").and_then(|v| v.as_i64());
    let tag_ids: Vec<i64> = body
        .get("tag_ids")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        .unwrap_or_default();
    let tag_names: Vec<String> = body
        .get("tag_names")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let limit_per_tag = body
        .get("limit_per_tag")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(import_limit_per_tag_default)
        .max(0);
    let unreferenced_only = body
        .get("unreferenced_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let hard_max = body
        .get("max_references_per_character")
        .and_then(|v| v.as_i64())
        .or_else(|| {
            body.get("seed_references_per_character")
                .and_then(|v| v.as_i64())
        })
        .unwrap_or_else(import_max_refs_per_character)
        .max(0);
    let candidate_limit = body
        .get("candidate_limit")
        .and_then(|v| v.as_i64())
        .filter(|v| *v > 0)
        .unwrap_or_else(import_job_candidate_limit)
        .clamp(50, 20_000);

    let mut run_guard = ImportJobRunGuard {
        conn,
        job_id: job_id.clone(),
        changed: prior_index_changes,
    };

    // Purge historical pseudo tag_single rows so those items can re-enter candidates.
    let purged_pseudo = purge_pseudo_tag_single_references(conn).unwrap_or(0);
    run_guard.changed |= purged_pseudo > 0;
    let cleanup = match crate::character_cleanup::cleanup_character_references(conn) {
        Ok(cleanup) => cleanup,
        Err(err) => {
            if let Some(obj) = job.as_object_mut() {
                obj.insert("status".into(), json!("failed"));
                obj.insert("failed".into(), json!(1));
                obj.insert("failures".into(), json!([{"error": err.to_string()}]));
                obj.insert("first_failure_reason".into(), json!(err.to_string()));
                obj.insert("finished_at".into(), json!(now()));
                obj.insert("busy".into(), json!(false));
                obj.insert("ok".into(), json!(false));
            }
            let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(ImportJob { value: job });
            return Err(err);
        }
    };
    let cleanup_deleted = cleanup
        .get("cleanup_deleted_reference_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    run_guard.changed |= cleanup_deleted > 0;

    let has_content_hash_col = conn
        .prepare("PRAGMA table_info(items)")
        .and_then(|mut stmt| {
            let mut found = false;
            for col in stmt.query_map([], |r| r.get::<_, String>(1))? {
                if col?.eq_ignore_ascii_case("content_hash") {
                    found = true;
                    break;
                }
            }
            Ok(found)
        })
        .unwrap_or(false);
    let content_hash_expr = if has_content_hash_col {
        "COALESCE(i.content_hash, '') AS content_hash"
    } else {
        "'' AS content_hash"
    };

    // Single-tag image candidates; exclude archives/videos and prefer items with no reference yet.
    let mut sql = format!(
        "SELECT i.id, i.file_path, i.artist_id, t.id AS tag_id, t.name AS tag_name,
                COALESCE(i.media_type, 'image') AS media_type,
                {content_hash_expr}
         FROM items i
         JOIN item_tags it ON it.item_id = i.id
         JOIN tags t ON t.id = it.tag_id
         LEFT JOIN (
             SELECT c2.name AS char_name, COUNT(*) AS ref_cnt
             FROM character_references cr2
             JOIN characters c2 ON c2.id = cr2.character_id
             WHERE cr2.source_type = 'tag_single'
             GROUP BY c2.name
         ) rc ON rc.char_name = t.name
         WHERE i.missing = 0
           AND COALESCE(i.is_archive, 0) = 0
           AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
           AND NOT EXISTS (
             SELECT 1 FROM item_tags it2 WHERE it2.item_id = i.id AND it2.tag_id != it.tag_id
           )",
    );
    let mut bind: Vec<Value> = Vec::new();
    if unreferenced_only {
        sql.push_str(
            " AND NOT EXISTS (
                SELECT 1 FROM character_references cr WHERE cr.item_id = i.id
              )",
        );
    }
    if let Some(aid) = artist_id {
        sql.push_str(" AND i.artist_id = ?");
        bind.push(json!(aid));
    }
    if !tag_ids.is_empty() {
        let ph = tag_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        sql.push_str(&format!(" AND t.id IN ({ph})"));
        for id in &tag_ids {
            bind.push(json!(id));
        }
    }
    if !tag_names.is_empty() {
        let ph = tag_names.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        sql.push_str(&format!(" AND t.name IN ({ph})"));
        for n in &tag_names {
            bind.push(json!(n));
        }
    }
    // Prefer characters that currently have fewer auto-refs (spread growth), then by tag/id.
    sql.push_str(
        " ORDER BY COALESCE(rc.ref_cnt, 0) ASC, t.name, i.id
          LIMIT ?",
    );
    bind.push(json!(candidate_limit));

    let mut stmt = conn.prepare(&sql)?;
    let params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = bind
        .iter()
        .map(|v| -> Box<dyn rusqlite::types::ToSql> {
            if let Some(i) = v.as_i64() {
                Box::new(i)
            } else {
                Box::new(v.as_str().unwrap_or("").to_string())
            }
        })
        .collect();
    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        params_vec.iter().map(|b| b.as_ref()).collect();

    type ImportCandidateRow = (i64, String, Option<i64>, i64, String, String, String);
    let rows: Vec<ImportCandidateRow> = stmt
        .query_map(param_refs.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let use_db_embedding_cache = !fake_import_embedding_enabled();
    let mut db_cached_embeddings = if use_db_embedding_cache {
        let hashes: Vec<&str> = rows
            .iter()
            .map(|r| r.6.as_str())
            .filter(|h| !h.is_empty())
            .collect();
        crate::character_ccip::load_cached_item_embeddings_batch(conn, &hashes)
    } else {
        std::collections::HashMap::new()
    };
    let mut newly_cached_embeddings: Vec<(String, Vec<f32>)> = Vec::new();
    let mut last_progress_sync = std::time::Instant::now();
    const PROGRESS_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

    let mut total = rows.len() as i64;
    let mut added = 0i64;
    let mut skipped_existing = 0i64;
    let mut skipped_low_similarity = 0i64;
    let mut skipped_duplicate = 0i64;
    let mut skipped_max = 0i64;
    let mut failed = 0i64;
    let mut processed = 0i64;
    let mut imported_character_ids = Vec::new();
    let mut failures: Vec<Value> = Vec::new();
    let mut cancelled = false;

    sync_import_job_progress(
        &job_id,
        total,
        processed,
        added,
        skipped_existing,
        skipped_low_similarity,
        skipped_duplicate,
        skipped_max,
        failed,
        "",
        &failures,
        &imported_character_ids,
    );

    let mut check_exists_stmt =
        conn.prepare("SELECT 1 FROM character_references WHERE item_id=? LIMIT 1")?;

    let mut row_index = 0usize;
    'tags: while row_index < rows.len() {
        if cancel_requested(&job_id) {
            cancelled = true;
            break;
        }
        let tag_name = rows[row_index].4.clone();
        let group_start = row_index;
        while row_index < rows.len() && rows[row_index].4 == tag_name {
            row_index += 1;
        }
        let group_len = row_index - group_start;
        let mut visited_in_group = 0usize;

        sync_import_job_progress(
            &job_id,
            total,
            processed,
            added,
            skipped_existing,
            skipped_low_similarity,
            skipped_duplicate,
            skipped_max,
            failed,
            &tag_name,
            &failures,
            &imported_character_ids,
        );

        let mut char_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM characters WHERE name=?",
                params![tag_name],
                |r| r.get(0),
            )
            .optional()?;
        let mut tag_single_count = char_id.map_or(0, |id| character_tag_single_count(conn, id));
        let mut reference_records = match char_id {
            Some(id) => crate::character_cleanup::load_character_refs(conn, id)?,
            None => Vec::new(),
        };
        let protected_ref_count = reference_records
            .iter()
            .filter(|r| !r.is_auto_tag_single())
            .count();
        let mut voting_core = crate::character_cleanup::stable_core_records(&reference_records);
        let seed_size = crate::character_cleanup::seed_core_size();
        let core_locked_by_protected = protected_ref_count >= seed_size;
        let raw_seed_needed = seed_size.saturating_sub(reference_records.len());
        let seed_window_target = if limit_per_tag > 0 {
            raw_seed_needed.min(limit_per_tag as usize)
        } else {
            raw_seed_needed
        };
        // Only pre-embed a small pool (at most 10 items) when seed diversity
        // selection is needed; when the character already has a stable seed
        // core (`seed_window_target == 0`), embed lazily in the post-seed loop
        // so `limit_per_tag` stops immediately without embedding hundreds of
        // extra images for that tag.
        let seed_window_end = if seed_window_target > 0 {
            row_index.min(group_start + 10)
        } else {
            group_start
        };
        let mut candidates: Vec<(i64, crate::character_cleanup::RefRec)> = Vec::new();

        for (item_id, path, candidate_artist_id, _tag_id, _, media_type, content_hash) in
            &rows[group_start..seed_window_end]
        {
            if cancel_requested(&job_id) {
                cancelled = true;
                break 'tags;
            }
            processed += 1;
            visited_in_group += 1;
            let exists = check_exists_stmt
                .query_row(params![item_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if exists {
                skipped_existing += 1;
                continue;
            }
            if hard_max > 0 && tag_single_count >= hard_max {
                skipped_max += 1;
                continue;
            }
            let embed_res = if use_db_embedding_cache && !content_hash.is_empty() {
                if let Some(cached) = db_cached_embeddings.get(content_hash) {
                    Ok(cached.clone())
                } else {
                    embed_for_import_with_roots(roots, *item_id, path, media_type).inspect(|v| {
                        db_cached_embeddings.insert(content_hash.clone(), v.clone());
                        newly_cached_embeddings.push((content_hash.clone(), v.clone()));
                    })
                }
            } else {
                embed_for_import_with_roots(roots, *item_id, path, media_type)
            };
            match embed_res {
                Ok(vector) => candidates.push((
                    *item_id,
                    crate::character_cleanup::RefRec::candidate(
                        *item_id,
                        vector,
                        *candidate_artist_id,
                        path,
                    ),
                )),
                Err(err) => {
                    failed += 1;
                    if failures.len() < 20 {
                        failures.push(json!({
                            "item_id": item_id,
                            "tag": tag_name,
                            "error": err.to_string(),
                        }));
                    }
                    last_progress_sync = std::time::Instant::now();
                    sync_import_job_progress(
                        &job_id,
                        total,
                        processed,
                        added,
                        skipped_existing,
                        skipped_low_similarity,
                        skipped_duplicate,
                        skipped_max,
                        failed,
                        &tag_name,
                        &failures,
                        &imported_character_ids,
                    );
                    if !fake_import_embedding_enabled()
                        && manual_reference_embedding_blocker().is_some()
                    {
                        break 'tags;
                    }
                }
            }
            if last_progress_sync.elapsed() >= PROGRESS_SYNC_INTERVAL {
                last_progress_sync = std::time::Instant::now();
                sync_import_job_progress(
                    &job_id,
                    total,
                    processed,
                    added,
                    skipped_existing,
                    skipped_low_similarity,
                    skipped_duplicate,
                    skipped_max,
                    failed,
                    &tag_name,
                    &failures,
                    &imported_character_ids,
                );
            }
        }

        let mut added_for_tag = 0i64;
        let seed_needed = seed_size
            .saturating_sub(reference_records.len())
            .min(candidates.len());
        let seed_target = if limit_per_tag > 0 {
            seed_needed.min(limit_per_tag as usize)
        } else {
            seed_needed
        };
        let seed_order = if seed_target > 0 {
            let candidate_refs: Vec<_> = candidates
                .iter()
                .map(|(_, reference)| reference.clone())
                .collect();
            crate::character_cleanup::select_diverse_indices(&candidate_refs, candidate_refs.len())
        } else {
            Vec::new()
        };
        let mut seed_considered = std::collections::HashSet::new();
        let mut seed_added = 0usize;
        for (position, &candidate_index) in seed_order.iter().enumerate() {
            if seed_added >= seed_target {
                break;
            }
            seed_considered.insert(candidate_index);
            let candidate = &candidates[candidate_index];
            let vote =
                crate::character_cleanup::core_vote_records(&candidate.1.vector, &voting_core);
            let is_dup = vote.duplicate
                || crate::character_cleanup::is_near_duplicate_of_any(
                    &candidate.1.vector,
                    &reference_records,
                );
            if is_dup {
                let remaining_needed = seed_target - seed_added;
                let replacements = seed_order[position + 1..]
                    .iter()
                    .filter(|&&index| {
                        let v = &candidates[index].1.vector;
                        !crate::character_cleanup::core_vote_records(v, &voting_core).duplicate
                            && !crate::character_cleanup::is_near_duplicate_of_any(
                                v,
                                &reference_records,
                            )
                    })
                    .count();
                if replacements >= remaining_needed {
                    skipped_duplicate += 1;
                    continue;
                }
            }
            if hard_max > 0 && tag_single_count >= hard_max {
                skipped_max += 1;
                continue;
            }
            let cid = ensure_character_id_for_tag(conn, &mut char_id, &tag_name)?;
            match insert_tag_single_reference(conn, cid, candidate.0, &candidate.1.vector) {
                Ok(()) => {
                    added += 1;
                    added_for_tag += 1;
                    seed_added += 1;
                    tag_single_count += 1;
                    run_guard.changed = true;
                    reference_records.push(candidate.1.clone());
                    if !core_locked_by_protected {
                        voting_core =
                            crate::character_cleanup::stable_core_records(&reference_records);
                    }
                    if !imported_character_ids.contains(&cid) {
                        imported_character_ids.push(cid);
                    }
                }
                Err(err) => {
                    failed += 1;
                    if failures.len() < 20 {
                        failures.push(json!({
                            "item_id": candidate.0,
                            "tag": tag_name,
                            "error": err.to_string(),
                        }));
                    }
                }
            }
        }

        for (candidate_index, candidate) in candidates.iter().enumerate() {
            if seed_considered.contains(&candidate_index) {
                continue;
            }
            if limit_per_tag > 0 && added_for_tag >= limit_per_tag {
                break;
            }
            let vote =
                crate::character_cleanup::core_vote_records(&candidate.1.vector, &voting_core);
            if vote.duplicate
                || crate::character_cleanup::is_near_duplicate_of_any(
                    &candidate.1.vector,
                    &reference_records,
                )
            {
                skipped_duplicate += 1;
                continue;
            }
            if !vote.supported {
                skipped_low_similarity += 1;
                continue;
            }
            if hard_max > 0 && tag_single_count >= hard_max {
                skipped_max += 1;
                continue;
            }
            let cid = ensure_character_id_for_tag(conn, &mut char_id, &tag_name)?;
            match insert_tag_single_reference(conn, cid, candidate.0, &candidate.1.vector) {
                Ok(()) => {
                    added += 1;
                    added_for_tag += 1;
                    tag_single_count += 1;
                    run_guard.changed = true;
                    reference_records.push(candidate.1.clone());
                    if !core_locked_by_protected {
                        voting_core =
                            crate::character_cleanup::stable_core_records(&reference_records);
                    }
                    if !imported_character_ids.contains(&cid) {
                        imported_character_ids.push(cid);
                    }
                }
                Err(err) => {
                    failed += 1;
                    if failures.len() < 20 {
                        failures.push(json!({
                            "item_id": candidate.0,
                            "tag": tag_name,
                            "error": err.to_string(),
                        }));
                    }
                }
            }
        }

        // Lazy post-seed evaluation for remaining rows in this tag group:
        // stops immediately once `limit_per_tag` or `hard_max` is satisfied.
        for (item_id, path, candidate_artist_id, _tag_id, _, media_type, content_hash) in
            &rows[seed_window_end..row_index]
        {
            if cancel_requested(&job_id) {
                cancelled = true;
                break 'tags;
            }
            if limit_per_tag > 0 && added_for_tag >= limit_per_tag {
                break;
            }
            if hard_max > 0 && tag_single_count >= hard_max {
                skipped_max += 1;
                break;
            }
            processed += 1;
            visited_in_group += 1;
            let exists = check_exists_stmt
                .query_row(params![item_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if exists {
                skipped_existing += 1;
                continue;
            }
            let embed_res = if use_db_embedding_cache && !content_hash.is_empty() {
                if let Some(cached) = db_cached_embeddings.get(content_hash) {
                    Ok(cached.clone())
                } else {
                    embed_for_import_with_roots(roots, *item_id, path, media_type).inspect(|v| {
                        db_cached_embeddings.insert(content_hash.clone(), v.clone());
                        newly_cached_embeddings.push((content_hash.clone(), v.clone()));
                    })
                }
            } else {
                embed_for_import_with_roots(roots, *item_id, path, media_type)
            };
            match embed_res {
                Ok(vector) => {
                    let candidate_rec = crate::character_cleanup::RefRec::candidate(
                        *item_id,
                        vector,
                        *candidate_artist_id,
                        path,
                    );
                    let vote = crate::character_cleanup::core_vote_records(
                        &candidate_rec.vector,
                        &voting_core,
                    );
                    if vote.duplicate
                        || crate::character_cleanup::is_near_duplicate_of_any(
                            &candidate_rec.vector,
                            &reference_records,
                        )
                    {
                        skipped_duplicate += 1;
                    } else if !vote.supported {
                        skipped_low_similarity += 1;
                    } else {
                        let cid = ensure_character_id_for_tag(conn, &mut char_id, &tag_name)?;
                        match insert_tag_single_reference(
                            conn,
                            cid,
                            *item_id,
                            &candidate_rec.vector,
                        ) {
                            Ok(()) => {
                                added += 1;
                                added_for_tag += 1;
                                tag_single_count += 1;
                                run_guard.changed = true;
                                reference_records.push(candidate_rec);
                                if !core_locked_by_protected {
                                    voting_core = crate::character_cleanup::stable_core_records(
                                        &reference_records,
                                    );
                                }
                                if !imported_character_ids.contains(&cid) {
                                    imported_character_ids.push(cid);
                                }
                            }
                            Err(err) => {
                                failed += 1;
                                if failures.len() < 20 {
                                    failures.push(json!({
                                        "item_id": item_id,
                                        "tag": tag_name,
                                        "error": err.to_string(),
                                    }));
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    failed += 1;
                    if failures.len() < 20 {
                        failures.push(json!({
                            "item_id": item_id,
                            "tag": tag_name,
                            "error": err.to_string(),
                        }));
                    }
                    last_progress_sync = std::time::Instant::now();
                    sync_import_job_progress(
                        &job_id,
                        total,
                        processed,
                        added,
                        skipped_existing,
                        skipped_low_similarity,
                        skipped_duplicate,
                        skipped_max,
                        failed,
                        &tag_name,
                        &failures,
                        &imported_character_ids,
                    );
                    if !fake_import_embedding_enabled()
                        && manual_reference_embedding_blocker().is_some()
                    {
                        break 'tags;
                    }
                }
            }
            if last_progress_sync.elapsed() >= PROGRESS_SYNC_INTERVAL {
                last_progress_sync = std::time::Instant::now();
                sync_import_job_progress(
                    &job_id,
                    total,
                    processed,
                    added,
                    skipped_existing,
                    skipped_low_similarity,
                    skipped_duplicate,
                    skipped_max,
                    failed,
                    &tag_name,
                    &failures,
                    &imported_character_ids,
                );
            }
        }

        let unvisited = group_len.saturating_sub(visited_in_group) as i64;
        if unvisited > 0 {
            total = (total - unvisited).max(processed);
        }
        last_progress_sync = std::time::Instant::now();
        sync_import_job_progress(
            &job_id,
            total,
            processed,
            added,
            skipped_existing,
            skipped_low_similarity,
            skipped_duplicate,
            skipped_max,
            failed,
            &tag_name,
            &failures,
            &imported_character_ids,
        );
    }
    if !newly_cached_embeddings.is_empty() {
        let pairs: Vec<(&str, &[f32])> = newly_cached_embeddings
            .iter()
            .map(|(h, v)| (h.as_str(), v.as_slice()))
            .collect();
        crate::character_ccip::store_cached_item_embeddings_batch(conn, &pairs);
    }

    let status = if cancelled {
        "cancelled"
    } else if added == 0 && failed > 0 {
        "failed"
    } else {
        "completed"
    };
    if run_guard.changed {
        rebuild_character_index(conn)?;
        run_guard.changed = false;
    }
    if let Some(obj) = job.as_object_mut() {
        obj.insert("status".into(), json!(status));
        obj.insert("total".into(), json!(processed));
        obj.insert("processed".into(), json!(processed));
        obj.insert("added".into(), json!(added));
        obj.insert("added_references".into(), json!(added));
        obj.insert("skipped_existing".into(), json!(skipped_existing));
        obj.insert(
            "skipped_low_similarity".into(),
            json!(skipped_low_similarity),
        );
        obj.insert("skipped_duplicate".into(), json!(skipped_duplicate));
        obj.insert("skipped_max_references".into(), json!(skipped_max));
        obj.insert("failed".into(), json!(failed));
        obj.insert("current_tag".into(), json!(""));
        obj.insert("failures".into(), json!(failures));
        if let Some(first) = failures.first() {
            obj.insert(
                "first_failure_reason".into(),
                first.get("error").cloned().unwrap_or_else(|| json!("")),
            );
        }
        obj.insert(
            "imported_character_ids".into(),
            json!(imported_character_ids),
        );
        obj.insert("purged_pseudo_tag_single".into(), json!(purged_pseudo));
        obj.insert("finished_at".into(), json!(now()));
        obj.insert("busy".into(), json!(false));
        obj.insert("ok".into(), json!(status == "completed"));
        obj.insert("cleanup".into(), cleanup);
    }
    {
        let mut guard = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(ImportJob { value: job.clone() });
    }
    Ok(job)
}

/// One idle tick: yield to scan/hash, clean stale tag_single, import a small
/// unreferenced batch. Default **disabled** (`CHARACTER_IMPORT_IDLE_ENABLED=0`).
pub fn run_idle_character_import_once(conn: &Connection) -> Result<Value> {
    if !character_import_idle_enabled() {
        return Ok(json!({"status": "skipped", "reason": "idle_disabled"}));
    }
    if !character_recognition_enabled() {
        return Ok(json!({"status": "skipped", "reason": "character_recognition_disabled"}));
    }
    if import_job_busy() {
        return Ok(json!({
            "status": "skipped",
            "reason": "import_job_active",
            "job": get_character_import_job(),
        }));
    }

    // Yield while scan is active.
    if let Ok(scan) = crate::scan::get_scan_state(conn) {
        if scan.get("status").and_then(|v| v.as_str()) == Some("scanning") {
            return Ok(json!({"status": "skipped", "reason": "scan_active"}));
        }
    }
    // Yield while hash backlog remains.
    if let Ok(hash) = crate::hash_status::hash_status_response(conn) {
        let remaining = hash
            .pointer("/items/remaining")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            + hash
                .pointer("/scan_candidates/remaining")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
        if remaining > 0 {
            return Ok(
                json!({"status": "skipped", "reason": "hash_active", "hash_remaining": remaining}),
            );
        }
    }

    let cleaned = cleanup_stale_tag_single_references(
        conn,
        env_i64("CHARACTER_IMPORT_STALE_TAG_SINGLE_REPAIR_BATCH_SIZE", 10),
    )
    .unwrap_or(0);

    // Idle: no per-character cap; small candidate slice only so one tick stays light.
    let body = json!({
        "unreferenced_only": true,
        "limit_per_tag": 0,
        "max_references_per_character": 0,
        "candidate_limit": env_i64("CHARACTER_IMPORT_IDLE_BATCH", 80).clamp(10, 500),
    });
    let job = start_character_import_job_with_index_changes(
        conn,
        &crate::media_roots::env_media_roots(),
        &body,
        cleaned > 0,
    )?;
    let added = job
        .get("added")
        .or_else(|| job.get("added_references"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cleanup_deleted = job
        .pointer("/cleanup/cleanup_deleted_reference_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if job.get("status").and_then(|v| v.as_str()) == Some("skipped") {
        return Ok(job);
    }
    if added == 0 && cleaned == 0 && cleanup_deleted == 0 {
        return Ok(json!({
            "status": "skipped",
            "reason": "no_candidates",
            "auto_deleted_stale_tag_single": cleaned,
            "job": job,
        }));
    }
    Ok(json!({
        "status": "completed",
        "auto_deleted_stale_tag_single": cleaned,
        "job": job,
        "added": added,
    }))
}

/// Background idle loop for primary mode. Safe to call once; no-op if disabled.
pub fn spawn_character_import_idle_worker(pool: std::sync::Arc<crate::db::DbPool>) {
    if !character_import_idle_enabled() {
        return;
    }
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let start_delay = env_i64("CHARACTER_IMPORT_IDLE_START_DELAY", 120).max(0) as u64;
    let interval_i = env_i64("CHARACTER_IMPORT_IDLE_INTERVAL", 60).max(5);
    let interval = interval_i as u64;
    let backoff = env_i64("CHARACTER_IMPORT_IDLE_BACKOFF_INTERVAL", 600).max(interval_i) as u64;
    std::thread::Builder::new()
        .name("character-import-idle".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(start_delay));
            let mut no_progress = 0u32;
            loop {
                let sleep_s = if no_progress <= 1 { interval } else { backoff };
                match pool.get() {
                    Ok(conn) => match run_idle_character_import_once(&conn) {
                        Ok(result) => {
                            let status =
                                result.get("status").and_then(|v| v.as_str()).unwrap_or("");
                            let added = result.get("added").and_then(|v| v.as_i64()).unwrap_or(0);
                            if status == "completed" && added > 0 {
                                no_progress = 0;
                            } else if status == "skipped" {
                                let reason =
                                    result.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                                if reason == "no_candidates" {
                                    no_progress = no_progress.saturating_add(1);
                                } else {
                                    // scan/hash busy: do not ramp backoff aggressively
                                    no_progress = 0;
                                }
                            } else {
                                no_progress = no_progress.saturating_add(1);
                            }
                        }
                        Err(e) => {
                            log_error!("character idle import error: {e}");
                            no_progress = 0;
                        }
                    },
                    Err(e) => log_error!("character idle import pool: {e}"),
                }
                std::thread::sleep(std::time::Duration::from_secs(sleep_s));
            }
        })
        .ok();
}

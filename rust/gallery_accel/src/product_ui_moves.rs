//! Move candidate group merging, auto-resolution, and artist suggestion confirmations.

use super::*;

// ---------------------------------------------------------------------------
// Move group merge + auto-resolve (simplified native paths)
// ---------------------------------------------------------------------------

pub fn merge_move_candidate_group(
    conn: &Connection,
    old_artist_id: i64,
    new_artist_id: i64,
) -> Result<Value> {
    merge_move_candidate_group_with_roots(
        conn,
        &crate::media_roots::MediaRoots {
            roots: Vec::new(),
            labels: Vec::new(),
            real_paths: Vec::new(),
        },
        old_artist_id,
        new_artist_id,
    )
}

pub fn merge_move_candidate_group_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    old_artist_id: i64,
    new_artist_id: i64,
) -> Result<Value> {
    if old_artist_id == new_artist_id {
        return Ok(json!({
            "action": "group_applied",
            "item_artist_id": old_artist_id,
            "candidate_artist_id": new_artist_id,
            "applied": 0,
            "stale": 0,
            "skipped": 0,
            "resolved_existing": 0,
            "applied_candidates": [],
            "skipped_candidates": [],
        }));
    }
    let moves: Vec<(i64, Option<i64>, String)> = conn
        .prepare(
            "SELECT mc.id, mc.scan_candidate_id, mc.new_path FROM move_candidates mc
             JOIN items i ON i.id = mc.item_id
             WHERE mc.status='pending' AND mc.reason='manual_needed'
               AND i.artist_id=? AND mc.artist_id=?",
        )?
        .query_map(params![old_artist_id, new_artist_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    let mut handled_scan_candidates = HashSet::new();
    let mut stale = 0i64;
    for (id, scan_candidate_id, _new_path) in moves {
        if let Some(scan_candidate_id) = scan_candidate_id {
            if !handled_scan_candidates.insert(scan_candidate_id) {
                continue;
            }
        }
        match apply_move_candidate_group_item_response_with_roots(
            conn,
            roots,
            id,
            old_artist_id,
            new_artist_id,
        ) {
            Ok(v) if v.get("action").and_then(|a| a.as_str()) == Some("moved") => {
                applied.push(json!({"id": id, "item_id": v.get("item_id")}));
            }
            Ok(v) => {
                let reason = v.get("reason").cloned().unwrap_or(json!(v
                    .get("action")
                    .cloned()
                    .unwrap_or(json!("not_moved"))));
                if reason == json!("candidate_stale") {
                    stale += 1;
                }
                skipped.push(json!({
                    "id": id,
                    "reason": reason
                }));
            }
            Err(e) => {
                if e.to_string() == "candidate_stale" {
                    stale += 1;
                }
                skipped.push(json!({"id": id, "reason": e.to_string()}));
            }
        }
    }
    Ok(json!({
        "action": "group_applied",
        "item_artist_id": old_artist_id,
        "candidate_artist_id": new_artist_id,
        "applied": applied.len(),
        "stale": stale,
        "skipped": skipped.len(),
        "resolved_existing": 0,
        "applied_candidates": applied,
        "skipped_candidates": skipped,
    }))
}

/// One pending move-candidate row joined with its item and duplicate counts:
/// (id, item_artist, candidate_artist, reason, scan_candidate_id, new_path,
/// item_hash, candidate_hash, missing, same_scan_candidate_count,
/// same_target_count, tag_count, active_hash_duplicates).
type AutoResolveMoveRow = (
    i64,
    i64,
    i64,
    String,
    Option<i64>,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
);

/// Reasons the resolver itself proves unique before it writes a row:
/// identical inode (`inode`) or a category-only rename (`category_rename`).
/// Every other reason in `move_candidates` exists because the resolver could
/// not decide (multiple missing old records, an active copy, an occupied
/// target, multiple inode or category matches), so automatic processing must
/// not confirm them: applying the first row would silently pick an identity
/// and inherit that record's tags.
pub(super) const AUTO_APPLY_MOVE_REASONS: &[&str] = &["inode", "category_rename"];

pub fn auto_resolve_move_candidates(conn: &Connection, limit: i64) -> Result<Value> {
    auto_resolve_move_candidates_with_roots(
        conn,
        &crate::media_roots::MediaRoots {
            roots: Vec::new(),
            labels: Vec::new(),
            real_paths: Vec::new(),
        },
        limit,
    )
}

pub fn auto_resolve_move_candidates_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    limit: i64,
) -> Result<Value> {
    let limit = if limit > 0 {
        limit.min(crate::MAX_BATCH_ITEM_LIMIT)
    } else {
        crate::DEFAULT_BATCH_ITEM_LIMIT
    };
    let moves: Vec<AutoResolveMoveRow> = conn
        .prepare_cached(
            // An auto-eligible row is one the loop below will actually apply
            // (cross-artist proven, ambiguous cluster, mark-as-new, or an
            // auto-apply reason). This must mirror the proof in the loop exactly;
            // if the proof changes, update both. Materializing `pending` with
            // window counts and `EXISTS` prevents SQLite from flattening and
            // re-evaluating the correlated subqueries twice per pending row.
            "WITH pending AS MATERIALIZED (
               SELECT mc.id AS id, i.artist_id AS item_artist_id, mc.artist_id AS candidate_artist_id,
                      mc.reason AS reason, mc.scan_candidate_id AS scan_candidate_id, mc.new_path AS new_path,
                      i.content_hash AS item_hash, COALESCE(sc.content_hash, '') AS candidate_hash,
                      i.missing AS i_missing,
                      CASE
                        WHEN mc.scan_candidate_id IS NULL THEN 0
                        ELSE COUNT(*) OVER (PARTITION BY mc.scan_candidate_id)
                      END AS group_count,
                      COUNT(*) OVER (PARTITION BY mc.new_path) AS target_count,
                      EXISTS(SELECT 1 FROM item_tags it WHERE it.item_id=i.id) AS tag_count,
                      EXISTS(
                        SELECT 1 FROM items dup
                         WHERE dup.missing=0 AND dup.id<>i.id
                           AND dup.hash_status='done'
                           AND dup.content_hash<>'' AND dup.content_hash=i.content_hash
                      ) AS active_hash_duplicates
                 FROM move_candidates mc
                 JOIN items i ON i.id=mc.item_id
                 LEFT JOIN scan_candidates sc ON sc.id=mc.scan_candidate_id
                 WHERE mc.status='pending'
             )
             SELECT *,
                (CASE
                   WHEN item_artist_id <> candidate_artist_id AND reason = 'manual_needed' AND i_missing = 1
                        AND item_hash <> '' AND item_hash = candidate_hash
                        AND active_hash_duplicates = 0 AND group_count >= 2 THEN 1
                   WHEN item_artist_id <> candidate_artist_id AND reason = 'manual_needed' AND i_missing = 1
                        AND item_hash <> '' AND item_hash = candidate_hash
                        AND active_hash_duplicates = 0 AND group_count = 1 AND target_count = 1 THEN 1
                   WHEN reason = 'manual_needed' AND i_missing = 0 AND tag_count = 0
                        AND group_count = 1 AND target_count = 1
                        AND item_hash <> '' AND item_hash = candidate_hash THEN 1
                   WHEN reason IN ('inode', 'category_rename')
                        AND group_count = 1 AND target_count = 1 AND i_missing = 1
                        AND active_hash_duplicates = 0
                        AND (item_hash = '' OR candidate_hash = '' OR item_hash = candidate_hash) THEN 1
                   ELSE 0
                 END) AS auto_eligible
             FROM pending
             ORDER BY auto_eligible DESC, id LIMIT ?",
        )?
        .query_map(params![limit], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut applied = 0i64;
    let mut added_as_new = 0i64;
    let mut skipped = 0i64;
    let mut left_for_manual = 0i64;
    let mut resolved_existing = 0i64;
    let mut stale = 0i64;
    let mut handled_scan_candidates = HashSet::new();
    for (
        id,
        item_artist_id,
        candidate_artist_id,
        reason,
        scan_candidate_id,
        _new_path,
        item_hash,
        candidate_hash,
        missing,
        group_count,
        target_count,
        tag_count,
        active_hash_duplicates,
    ) in moves
    {
        // Re-prove the match is unambiguous before applying it automatically:
        // one pending candidate for the scan candidate, one for the new path,
        // a missing old record, no live copy sharing the hash, and hash
        // agreement whenever both sides know it.
        let hash_agrees =
            item_hash.is_empty() || candidate_hash.is_empty() || item_hash == candidate_hash;
        let auto_appliable = AUTO_APPLY_MOVE_REASONS.contains(&reason.as_str())
            && group_count == 1
            && target_count == 1
            && missing == 1
            && active_hash_duplicates == 0
            && hash_agrees;
        // Cross-artist automatic handling needs the same proof as the shared
        // write: a completed hash on both sides that actually agrees, a still
        // missing source, no live copy of the content and no competing edge.
        // Without it the background worker would merge the first row of an
        // ambiguous cluster and inherit that record's tags.
        let cross_artist_proven = item_artist_id != candidate_artist_id
            && reason == "manual_needed"
            && missing == 1
            && !item_hash.is_empty()
            && item_hash == candidate_hash
            && group_count == 1
            && target_count == 1
            && active_hash_duplicates == 0;
        // An ambiguous cross-artist cluster (several missing old records all
        // claim the same new file) must not be rewritten onto one old record,
        // because that would silently adopt that record's dates and history.
        // Give the new file its own record and inherit the union of the
        // cluster's tags; sources that disagree on tags (or that also wait on
        // another target) are not blocked, because this path rewrites nothing
        // and every pending target of a source shares its content hash.
        let ambiguous_cluster = item_artist_id != candidate_artist_id
            && reason == "manual_needed"
            && group_count >= 2
            && missing == 1
            && !item_hash.is_empty()
            && item_hash == candidate_hash
            && active_hash_duplicates == 0;
        if ambiguous_cluster {
            if let Some(scan_candidate_id) = scan_candidate_id {
                if !handled_scan_candidates.insert(scan_candidate_id) {
                    continue;
                }
            }
            match resolve_ambiguous_cluster_as_new_response(conn, roots, id) {
                Ok(v) if v.get("action").and_then(|a| a.as_str()) == Some("new") => {
                    added_as_new += 1;
                }
                _ => {
                    left_for_manual += 1;
                }
            }
            continue;
        }
        let result = if cross_artist_proven {
            if let Some(scan_candidate_id) = scan_candidate_id {
                if !handled_scan_candidates.insert(scan_candidate_id) {
                    continue;
                }
            }
            apply_move_candidate_group_item_response_with_roots(
                conn,
                roots,
                id,
                item_artist_id,
                candidate_artist_id,
            )
        } else if reason == "manual_needed"
            && missing == 0
            && tag_count == 0
            && group_count == 1
            && target_count == 1
            && !item_hash.is_empty()
            && item_hash == candidate_hash
        {
            crate::scan_candidates_write::mark_move_candidate_new_response_with_roots(
                conn, roots, id,
            )
        } else if auto_appliable {
            apply_move_candidate_response_with_roots(conn, roots, id)
        } else {
            // Ambiguous or blocked: keep it pending for the 待判断 list instead
            // of picking one old record on the user's behalf.
            left_for_manual += 1;
            continue;
        };
        match result {
            Ok(v) if v.get("action").and_then(|a| a.as_str()) == Some("moved") => applied += 1,
            Ok(v) if v.get("action").and_then(|a| a.as_str()) == Some("new") => added_as_new += 1,
            Ok(v) if v.get("action").and_then(|a| a.as_str()) == Some("existing") => {
                resolved_existing += 1
            }
            Ok(v)
                if v.get("action").and_then(|a| a.as_str()) == Some("no_match")
                    && v.get("reason").and_then(|r| r.as_str()) == Some("candidate_stale") =>
            {
                stale += 1
            }
            Err(e) if e.to_string() == "candidate_stale" => stale += 1,
            _ => skipped += 1,
        }
    }
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM move_candidates WHERE status='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(json!({
        "action": "auto_processed",
        "resolved_existing": resolved_existing,
        "applied": applied,
        "added_as_new": added_as_new,
        "stale": stale,
        "skipped": skipped,
        "left_for_manual": left_for_manual,
        "remaining": remaining,
    }))
}

// ---------------------------------------------------------------------------
// Artist suggestion confirm
// ---------------------------------------------------------------------------

pub fn confirm_artist_suggestion(conn: &Connection, item_id: i64, artist_id: i64) -> Result<Value> {
    let artist_name: String = conn
        .query_row(
            "SELECT name FROM artists WHERE id=?",
            params![artist_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    // Best-effort schema: create suggestion table row if present.
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS artist_suggestions (
            item_id INTEGER NOT NULL,
            artist_id INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            reason TEXT NOT NULL DEFAULT '',
            fused_score REAL,
            confirmed_at REAL,
            PRIMARY KEY (item_id, artist_id)
        )",
        [],
    );
    conn.execute(
        "INSERT INTO artist_suggestions (item_id, artist_id, status, reason, confirmed_at)
         VALUES (?, ?, 'confirmed', 'manual', ?)
         ON CONFLICT(item_id, artist_id) DO UPDATE SET
           status='confirmed', reason='manual', confirmed_at=excluded.confirmed_at",
        params![item_id, artist_id, now()],
    )?;
    Ok(json!({
        "ok": true,
        "item_id": item_id,
        "artist_id": artist_id,
        "artist_name": artist_name,
        "status": "confirmed",
    }))
}

//! Folder rename plan confirmation and auto-run operations.

use super::*;

// ---------------------------------------------------------------------------
// Folder plan confirm / unconfirm / auto run
// ---------------------------------------------------------------------------

pub fn reconfirm_plan(conn: &Connection, roots: &MediaRoots, plan_id: i64) -> Result<Value> {
    let check = crate::folder_archive::check_plan_paths(conn, roots, plan_id)?;
    if let Some(reason) = check.reason {
        let permission_path = check
            .permission_path
            .as_deref()
            .map(|path| format!(": {path}"))
            .unwrap_or_default();
        return Err(anyhow!(
            "plan is not physically ready for reconfirmation: {}{}",
            crate::folder_archive::archive_failure_message(&reason),
            permission_path,
        ));
    }
    let n = conn.execute(
        "UPDATE folder_rename_plans
         SET status='confirmed', confirmed_at=?, confirmation_source='manual', updated_at=?
         WHERE id=? AND status IN ('ready','needs_tags','manual_review','confirmed','draft')",
        params![now(), now(), plan_id],
    )?;
    if n == 0 {
        return Err(anyhow!("plan not found or not confirmable"));
    }
    Ok(json!({"ok": true, "id": plan_id, "status": "confirmed"}))
}

pub fn unconfirm_plan(conn: &Connection, plan_id: i64) -> Result<Value> {
    let n = conn.execute(
        "UPDATE folder_rename_plans
         SET status='ready', confirmed_at=NULL, confirmation_source='', updated_at=?
         WHERE id=? AND status='confirmed'",
        params![now(), plan_id],
    )?;
    if n == 0 {
        return Err(anyhow!("plan not found or not confirmed"));
    }
    Ok(json!({"ok": true, "id": plan_id, "status": "ready"}))
}

pub fn confirm_all_artist_plans(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
) -> Result<Value> {
    crate::folder_archive::ensure_folder_schema(conn)?;
    let plan_ids: Vec<i64> = conn
        .prepare(
            "SELECT id FROM folder_rename_plans
             WHERE artist_id=? AND status IN ('ready', 'needs_tags', 'manual_review', 'draft')
               AND (target_folder != '' OR (plan_kind='split_by_tag' AND split_actions != '[]'))",
        )?
        .query_map(params![artist_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut ready_ids = Vec::with_capacity(plan_ids.len());
    let mut failed = 0i64;
    for plan_id in plan_ids {
        match crate::folder_archive::check_plan_paths(conn, roots, plan_id) {
            Ok(check) if check.reason.is_none() => ready_ids.push(plan_id),
            _ => failed += 1,
        }
    }
    let mut confirmed = 0i64;
    if !ready_ids.is_empty() {
        let ts = now();
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE folder_rename_plans
                 SET status='confirmed', confirmed_at=?, confirmation_source='manual', updated_at=?
                 WHERE id=? AND status IN ('ready','needs_tags','manual_review','confirmed','draft')",
            )?;
            for plan_id in ready_ids {
                let n = stmt.execute(params![ts, ts, plan_id])?;
                if n > 0 {
                    confirmed += 1;
                } else {
                    failed += 1;
                }
            }
        }
        tx.commit()?;
    }
    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "confirmed": confirmed,
        "failed": failed,
    }))
}

pub fn folder_rename_auto_run(
    conn: &Connection,
    roots: &crate::media_roots::MediaRoots,
    artist_id: i64,
) -> Result<Value> {
    let auto_named =
        crate::folder_archive::auto_name_artist_draft_plans(conn, roots, &[artist_id])?;
    let confirmed = conn.execute(
        "UPDATE folder_rename_plans
         SET status='confirmed', confirmed_at=?, confirmation_source='auto', updated_at=?
         WHERE artist_id=? AND status='ready'
           AND (target_folder != '' OR (plan_kind='split_by_tag' AND split_actions != '[]'))",
        params![now(), now(), artist_id],
    )?;
    Ok(json!({
        "ok": true,
        "status": "confirmed",
        "scope": "manual_artist",
        "artist_id": artist_id,
        "auto_named": auto_named,
        "auto_confirmed": confirmed,
        "message": "confirm_current_artist_plans",
    }))
}

pub fn unconfirm_all_artist_plans(conn: &Connection, artist_id: i64) -> Result<Value> {
    crate::folder_archive::ensure_folder_schema(conn)?;
    let updated = conn.execute(
        "UPDATE folder_rename_plans
         SET status='ready', confirmed_at=NULL, confirmation_source='', updated_at=?
         WHERE artist_id=? AND status='confirmed'",
        params![now(), artist_id],
    )?;
    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "unconfirmed": updated,
    }))
}

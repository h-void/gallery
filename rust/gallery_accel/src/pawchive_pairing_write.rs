//! Write half of same-day pairing: revocable user links and baseline exclusions.

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection};

use crate::pawchive::{query_opt, query_vec, work_id_for};
use crate::pawchive_groups::{content_group_locations, ensure_content_group_schema};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingOutcome {
    Recorded {
        work_id: String,
        group_id: String,
        basis: String,
    },
    Conflict {
        linked_group: String,
    },
    SharesContent {
        group_id: String,
    },
    NotFound(&'static str),
}

/// Record a revocable user link between a post and a content group against current revisions.
pub fn record_group_pairing(
    conn: &Connection,
    post_db_id: i64,
    group_id: &str,
    basis: &str,
    confidence: f64,
    shared: bool,
) -> Result<PairingOutcome> {
    ensure_content_group_schema(conn)?;
    let Some((work_id, manifest_version)) = work_of_post(conn, post_db_id)? else {
        return Ok(PairingOutcome::NotFound("post"));
    };
    let Some(generation) = query_opt(
        conn,
        "SELECT generation FROM content_groups WHERE group_id = ?1",
        params![group_id],
        |row| row.get::<_, i64>(0),
    )?
    else {
        return Ok(PairingOutcome::NotFound("group"));
    };
    let existing: Vec<(String, String)> = query_vec(
        conn,
        "SELECT group_id, work_id FROM work_group_links
             WHERE (work_id = ?1 OR group_id = ?2) AND revoked_at = '' ORDER BY id",
        params![work_id, group_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    for (linked_group, linked_work) in &existing {
        if linked_group == group_id && linked_work == &work_id {
            return Ok(PairingOutcome::Recorded {
                work_id,
                group_id: group_id.to_string(),
                basis: basis.to_string(),
            });
        }
        if linked_group == group_id && linked_work != &work_id && !shared {
            return Ok(PairingOutcome::SharesContent {
                group_id: group_id.to_string(),
            });
        }
        if linked_work == &work_id && linked_group != group_id && !shared {
            return Ok(PairingOutcome::Conflict {
                linked_group: linked_group.clone(),
            });
        }
    }
    conn.execute(
        "INSERT INTO work_group_links
             (work_id, group_id, basis, confidence, shared, manifest_version, group_generation,
              created_at, revoked_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '')
         ON CONFLICT(work_id, group_id) DO UPDATE SET
             basis = excluded.basis, confidence = excluded.confidence, shared = excluded.shared,
             manifest_version = excluded.manifest_version,
             group_generation = excluded.group_generation,
             created_at = excluded.created_at, revoked_at = ''",
        params![
            work_id,
            group_id,
            basis,
            confidence,
            i64::from(shared),
            manifest_version,
            generation,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(PairingOutcome::Recorded {
        work_id,
        group_id: group_id.to_string(),
        basis: basis.to_string(),
    })
}

pub fn list_work_group_links(
    conn: &Connection,
    post_db_id: i64,
) -> Result<Vec<(String, String, String, bool)>> {
    ensure_content_group_schema(conn)?;
    let Some((work_id, _)) = work_of_post(conn, post_db_id)? else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "SELECT group_id, basis, created_at, shared FROM work_group_links
         WHERE work_id = ?1 AND revoked_at = '' ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![work_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, i64>(3)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn revoke_group_pairing(conn: &Connection, post_db_id: i64, group_id: &str) -> Result<bool> {
    ensure_content_group_schema(conn)?;
    let Some((work_id, _)) = work_of_post(conn, post_db_id)? else {
        return Ok(false);
    };
    Ok(conn.execute(
        "UPDATE work_group_links SET revoked_at = ?1
         WHERE work_id = ?2 AND group_id = ?3 AND revoked_at = ''",
        params![Utc::now().to_rfc3339(), work_id, group_id],
    )? > 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineOutcome {
    Excluded,
    Restored,
    Paired { work_id: String },
    Unchanged,
    NotFound,
}

/// Exclude a content group from the reconciliation baseline (or restore it), versioned by generation.
pub fn set_group_baseline_exclusion(
    conn: &Connection,
    group_id: &str,
    excluded: bool,
    reason: &str,
) -> Result<BaselineOutcome> {
    ensure_content_group_schema(conn)?;
    let Some(current): Option<String> = query_opt(
        conn,
        "SELECT COALESCE(baseline_state, '') FROM content_groups WHERE group_id = ?1",
        params![group_id],
        |row| row.get(0),
    )?
    else {
        return Ok(BaselineOutcome::NotFound);
    };
    if excluded {
        if let Some(work_id) = query_opt(
            conn,
            "SELECT work_id FROM work_group_links
                 WHERE group_id = ?1 AND revoked_at = '' LIMIT 1",
            params![group_id],
            |row| row.get::<_, String>(0),
        )? {
            return Ok(BaselineOutcome::Paired { work_id });
        }
    }
    let already = if excluded {
        current == "excluded"
    } else {
        current != "excluded"
    };
    // Re-stamp `baseline_generation = generation` atomically; keep the initial reason when unchanged.
    conn.execute(
        "UPDATE content_groups
         SET baseline_state = ?1,
             baseline_reason = CASE WHEN ?5 = 1 THEN ?4 ELSE baseline_reason END,
             baseline_at = ?2, updated_at = ?2, baseline_generation = generation
         WHERE group_id = ?3",
        params![
            if excluded { "excluded" } else { "active" },
            Utc::now().to_rfc3339(),
            group_id,
            reason,
            i64::from(!already)
        ],
    )?;
    if already {
        return Ok(BaselineOutcome::Unchanged);
    }
    Ok(if excluded {
        BaselineOutcome::Excluded
    } else {
        BaselineOutcome::Restored
    })
}

pub fn group_is_excluded(
    conn: &Connection,
    group_id: &str,
    expected_generation: i64,
) -> Result<bool> {
    ensure_content_group_schema(conn)?;
    let Some((state, excluded_generation)): Option<(String, i64)> = query_opt(
        conn,
        "SELECT COALESCE(baseline_state, ''), COALESCE(baseline_generation, 0)
             FROM content_groups WHERE group_id = ?1",
        params![group_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    else {
        return Ok(false);
    };
    Ok(
        state == "excluded"
            && excluded_generation > 0
            && excluded_generation >= expected_generation,
    )
}

pub(crate) fn work_of_post(conn: &Connection, post_db_id: i64) -> Result<Option<(String, i64)>> {
    let row: Option<(String, String, String, String, i64)> = query_opt(
        conn,
        "SELECT s.site_id, s.service, s.user_id, p.post_id, p.manifest_version
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id = ?1",
        params![post_db_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    Ok(row.map(|(site, service, creator, post_id, version)| {
        (work_id_for(&site, &service, &creator, &post_id), version)
    }))
}

pub fn group_location_paths(conn: &Connection, group_id: &str) -> Result<Vec<String>> {
    Ok(content_group_locations(conn, group_id)
        .with_context(|| format!("read locations of group {group_id}"))?
        .into_iter()
        .map(|loc| loc.relative_path)
        .collect())
}

//! Scan already-published subscription files, independently of download rounds.
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use rusqlite::{params, Connection};

use crate::{
    media_roots::MediaRoots,
    pawchive::{get_pawchive_settings, query_opt, query_vec},
    scan::ScanControl,
};

pub fn pending_posts(conn: &Connection) -> Result<Vec<i64>> {
    let settings = get_pawchive_settings(conn)?;
    if !settings.enabled || !settings.auto_ingest {
        return Ok(Vec::new());
    }
    query_vec(
        conn,
        "SELECT f.post_id FROM download_publish_jobs j
        JOIN kemono_files f ON f.publish_job_id=j.id
        WHERE j.engine='pawchive' AND j.stage='published'
          AND (COALESCE(j.error_message,'')='' OR j.updated_at < strftime('%s','now')-60)
        GROUP BY f.post_id ORDER BY MIN(j.updated_at),f.post_id LIMIT 4",
        [],
        |r| r.get(0),
    )
}

fn lookup_post_artist_id(conn: &Connection, post_id: i64) -> Option<i64> {
    query_opt(
        conn,
        "SELECT s.artist_id FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id=p.subscription_id
         WHERE p.id=?1 AND s.artist_id IS NOT NULL",
        [post_id],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .flatten()
    .filter(|&id| id > 0)
}

pub fn import_post(
    conn: &Connection,
    post_id: i64,
    roots: &MediaRoots,
    control: &Arc<ScanControl>,
    automatic: bool,
) -> Result<usize> {
    if automatic {
        let settings = get_pawchive_settings(conn)?;
        if !settings.enabled || !settings.auto_ingest {
            return Ok(0);
        }
    }
    let _guard = match lookup_post_artist_id(conn, post_id) {
        Some(artist_id) => control.try_claim_artist(artist_id),
        None => control.try_claim(),
    }
    .ok_or_else(|| anyhow!("扫描或文件操作正在进行，稍后重试"))?;
    let result = import_inner(conn, post_id, roots, control, automatic);
    if let Err(error) = &result {
        conn.execute(
            "UPDATE download_publish_jobs SET error_message=?1,updated_at=strftime('%s','now')
            WHERE stage='published' AND engine='pawchive'
              AND id IN (SELECT publish_job_id FROM kemono_files WHERE post_id=?2)",
            params![error.to_string(), post_id],
        )?;
    }
    result
}

struct PublishedFile {
    id: i64,
    path: String,
    hash: String,
    artist_id: Option<i64>,
    artist_path: Option<String>,
    subscription_id: i64,
    subscription_target_dir: String,
    subscription_user_id: String,
}

fn import_inner(
    conn: &Connection,
    post_id: i64,
    roots: &MediaRoots,
    control: &ScanControl,
    automatic: bool,
) -> Result<usize> {
    let jobs = query_vec(
        conn,
        "SELECT j.id,j.target_path,j.expected_blake3,a.id,a.path,s.id,s.target_dir,s.user_id
        FROM download_publish_jobs j JOIN kemono_files f ON f.publish_job_id=j.id
        JOIN kemono_posts p ON p.id=f.post_id
        JOIN kemono_subscriptions s ON s.id=p.subscription_id
        LEFT JOIN artists a ON a.id=s.artist_id
        WHERE j.engine='pawchive' AND j.stage='published' AND p.id=?1 ORDER BY j.id LIMIT 500",
        [post_id],
        |r| {
            Ok(PublishedFile {
                id: r.get(0)?,
                path: r.get(1)?,
                hash: r.get(2)?,
                artist_id: r.get(3)?,
                artist_path: r.get(4)?,
                subscription_id: r.get(5)?,
                subscription_target_dir: r.get(6)?,
                subscription_user_id: r.get(7)?,
            })
        },
    )?;
    let mut folders = BTreeMap::<(i64, PathBuf, PathBuf), Vec<(i64, PathBuf, String)>>::new();
    for job in jobs {
        // Bind unregistered subscription folder as a library artist once so subsequent rounds reuse it.
        let (artist_id, artist_path) = match job.artist_id.zip(job.artist_path) {
            Some(bound) => bound,
            None => {
                let (artist_id, artist_path) = crate::scan::ensure_artist_for_folder(
                    conn,
                    roots,
                    &job.subscription_target_dir,
                    &job.subscription_user_id,
                )?
                .ok_or_else(|| anyhow!("作品未绑定画师，且下载目录不在授权媒体目录内"))?;
                conn.execute(
                    "UPDATE kemono_subscriptions SET artist_id = ?1, updated_at = ?2
                     WHERE id = ?3 AND artist_id IS NULL",
                    params![artist_id, Utc::now().to_rfc3339(), job.subscription_id],
                )?;
                (artist_id, artist_path)
            }
        };
        let artist = roots.map_to_real(&artist_path)?;
        let target = roots.map_to_real(&job.path)?;
        if !target.starts_with(&artist)
            || !crate::media_roots::path_under_authorized_roots(&target, roots)
        {
            bail!("已发布文件不在该画师授权目录内");
        }
        let folder = target
            .parent()
            .ok_or_else(|| anyhow!("已发布文件缺少父目录"))?
            .to_path_buf();
        folders
            .entry((artist_id, artist, folder))
            .or_default()
            .push((job.id, target, job.hash));
    }
    let mut count = 0;
    for ((artist_id, artist, folder), jobs) in folders {
        if automatic {
            let settings = get_pawchive_settings(conn)?;
            if !settings.enabled || !settings.auto_ingest {
                break;
            }
        }
        let size = jobs.len();
        crate::netdisk_import::index_published_files(
            conn, roots, control, artist_id, &artist, &folder, jobs,
        )?;
        count += size;
    }
    crate::pawchive::link_evidence_to_items(conn)?;
    Ok(count)
}

//! Publish completed JD artifacts unchanged, preserving downloader sources.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use crate::ingest_publish::{
    mark_job_ingested, publish_completed_file_computing_hash, IngestPublishRequest,
};
use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::netdisk::{
    blake3_file, load_netdisk_settings, queue_bridge_command, resolve_netdisk_staging_directory,
    BridgeTask, BRIDGE_TASK_SETTLED,
};
use crate::pawchive::{
    ensure_columns, get_pawchive_settings, query_opt, query_vec, with_stable_suffix, FileCategory,
    PostNamingContext,
};
use crate::scan::{run_scan_inner, ScanControl};

pub fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS netdisk_import_status (
            task_id TEXT PRIMARY KEY, error TEXT NOT NULL DEFAULT '',
            updated_at REAL NOT NULL, retry_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS netdisk_task_naming (
            task_id TEXT PRIMARY KEY REFERENCES netdisk_bridge_tasks(task_id) ON DELETE CASCADE,
            snapshot TEXT NOT NULL
         );",
    )?;
    ensure_columns(
        conn,
        "netdisk_import_status",
        &[("retry_count", "INTEGER NOT NULL DEFAULT 0")],
    )
}

pub(crate) fn clear_stale_imported_errors(conn: &Connection) -> Result<usize> {
    let tables_ready: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'table'
           AND name IN ('netdisk_import_status', 'netdisk_bridge_tasks', 'download_publish_jobs')",
        [],
        |r| r.get(0),
    )?;
    if tables_ready < 3 {
        return Ok(0);
    }
    let has_errors: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM netdisk_import_status WHERE error != '')",
        [],
        |r| r.get(0),
    )?;
    if !has_errors {
        return Ok(0);
    }
    Ok(conn.execute(
        "UPDATE netdisk_import_status
         SET error = '', retry_count = 0, updated_at = strftime('%s','now')
         WHERE error != ''
           AND EXISTS (
               SELECT 1 FROM netdisk_bridge_tasks t
               WHERE t.task_id = netdisk_import_status.task_id
                 AND t.state = ?1
                 AND COALESCE(json_array_length(t.expected), 0) > 0
                 AND (SELECT COUNT(*) FROM download_publish_jobs j
                      WHERE j.engine = 'netdisk' AND j.source_job_id = t.task_id
                        AND j.manifest_version = t.manifest_version AND j.stage = 'ingested')
                     >= json_array_length(t.expected)
           )",
        params![BRIDGE_TASK_SETTLED],
    )?)
}

pub fn import_error(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    Ok(query_opt(
        conn,
        "SELECT NULLIF(error, '') FROM netdisk_import_status WHERE task_id=?1",
        [task_id],
        |r| r.get::<_, Option<String>>(0),
    )?
    .flatten())
}

/// `(delivered, total)` for one task (counts delivered-unindexed files with `item_id NULL`).
pub fn task_import_state(conn: &Connection, task: &BridgeTask) -> Result<(i64, i64)> {
    let linked: i64 = conn.query_row(
        "SELECT COUNT(*) FROM download_publish_jobs WHERE engine='netdisk'
         AND source_job_id=?1 AND manifest_version=?2 AND stage='ingested'",
        params![task.task_id, task.manifest_version],
        |r| r.get(0),
    )?;
    Ok((linked, task.expected.len() as i64))
}

pub fn pending_auto_imports(conn: &Connection, bridge_id: &str) -> Result<Vec<String>> {
    ensure_schema(conn)?;
    let settings = load_netdisk_settings(conn)?;
    if !settings.enabled || !settings.auto_import {
        return Ok(Vec::new());
    }
    query_vec(
        conn,
        "SELECT t.task_id FROM netdisk_bridge_tasks t
         LEFT JOIN netdisk_import_status s ON s.task_id=t.task_id
         WHERE t.bridge_id=?1 AND t.state='confirmed'
           AND NOT EXISTS (
               SELECT 1 FROM netdisk_bridge_commands c
               WHERE c.job_id = t.task_id AND c.action = 'remove' AND c.status = 'confirmed'
           )
           AND (
             s.task_id IS NULL
             OR (
               (s.error != ''
                OR (COALESCE(json_array_length(t.expected), 0) > 0
                    AND (SELECT COUNT(*) FROM download_publish_jobs
                         WHERE engine='netdisk' AND source_job_id=t.task_id
                           AND manifest_version=t.manifest_version AND stage='ingested')
                        < json_array_length(t.expected)))
               AND COALESCE(s.retry_count, 0) < 5
               AND s.updated_at < strftime('%s','now') - CASE
                   WHEN COALESCE(s.retry_count, 0) <= 1 THEN 60
                   WHEN s.retry_count = 2 THEN 300
                   WHEN s.retry_count = 3 THEN 900
                   ELSE 3600 END
             )
           )
         ORDER BY COALESCE(s.updated_at,0), t.created_at LIMIT 4",
        [bridge_id],
        |r| r.get(0),
    )
}

struct ImportDestination {
    artist_id: i64,
    artist: PathBuf,
    folder: PathBuf,
    names: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TaskNaming {
    artist_id: Option<i64>,
    artist_name: String,
    artist_path: String,
    target_dir: String,
    post_id: String,
    title: String,
    date: Option<String>,
    service: String,
    user_id: String,
    import_dir: String,
    templates: crate::pawchive::PawchiveSettings,
}

pub(crate) fn freeze_task_naming(conn: &Connection, task_id: &str, post_id: i64) -> Result<()> {
    let import_dir = load_netdisk_settings(conn)?.import_dir;
    let templates = get_pawchive_settings(conn)?;
    let value = conn.query_row(
        "SELECT a.id, COALESCE(a.name, s.user_id), COALESCE(a.path, ''), s.target_dir,
                p.post_id, COALESCE(p.title, ''), p.published_at, s.service, s.user_id
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id=p.subscription_id
         LEFT JOIN artists a ON a.id=s.artist_id WHERE p.id=?1",
        [post_id],
        |r| {
            Ok(TaskNaming {
                artist_id: r.get(0)?,
                artist_name: r.get(1)?,
                artist_path: r.get(2)?,
                target_dir: r.get(3)?,
                post_id: r.get(4)?,
                title: r.get(5)?,
                date: r.get(6)?,
                service: r.get(7)?,
                user_id: r.get(8)?,
                import_dir: import_dir.clone(),
                templates: templates.clone(),
            })
        },
    )?;
    conn.execute(
        "INSERT INTO netdisk_task_naming(task_id, snapshot) VALUES(?1, ?2)",
        params![task_id, serde_json::to_string(&value)?],
    )?;
    Ok(())
}

pub(crate) fn freeze_adhoc_task_naming(
    conn: &Connection,
    task_id: &str,
    artist_id: i64,
    title: Option<&str>,
    date: Option<&str>,
) -> Result<()> {
    ensure_schema(conn)?;
    let (artist_name, artist_path): (String, String) = query_opt(
        conn,
        "SELECT COALESCE(name, ''), COALESCE(path, '') FROM artists WHERE id=?1",
        [artist_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .ok_or_else(|| anyhow!("画师 ID {artist_id} 不存在"))?;
    if artist_path.trim().is_empty() {
        bail!("画师 {artist_id} 缺少有效目录路径");
    }
    let short_id: String = task_id
        .strip_prefix("job_")
        .unwrap_or(task_id)
        .chars()
        .take(8)
        .collect();
    let effective_title = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("netdisk_{short_id}"));
    let effective_date = date
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| Some(chrono::Utc::now().format("%Y-%m-%d").to_string()));
    let mut templates = get_pawchive_settings(conn)?;
    let trimmed_tpl = templates.folder_template.trim().trim_start_matches('/');
    let stripped_tpl = trimmed_tpl
        .strip_prefix("{user}/")
        .or_else(|| trimmed_tpl.strip_prefix("{artist}/"))
        .unwrap_or(trimmed_tpl)
        .trim_matches('/');
    templates.folder_template = if stripped_tpl.is_empty() {
        "{date} {title}".to_string()
    } else {
        stripped_tpl.to_string()
    };
    let value = TaskNaming {
        artist_id: Some(artist_id),
        artist_name: artist_name.clone(),
        artist_path: artist_path.clone(),
        target_dir: artist_path,
        post_id: short_id,
        title: effective_title,
        date: effective_date,
        service: "netdisk".to_string(),
        user_id: artist_name,
        import_dir: String::new(),
        templates,
    };
    conn.execute(
        "INSERT INTO netdisk_task_naming(task_id, snapshot) VALUES(?1, ?2)",
        params![task_id, serde_json::to_string(&value)?],
    )?;
    Ok(())
}

fn destination(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
    sources: &[PathBuf],
) -> Result<ImportDestination> {
    if task.post_id > 0 {
        let current: i64 = conn.query_row(
            "SELECT manifest_version FROM kemono_posts WHERE id=?1",
            [task.post_id],
            |r| r.get(0),
        )?;
        if current != task.manifest_version {
            bail!("作品清单已变化，请核对原任务");
        }
    }
    let raw: String = match query_opt(
        conn,
        "SELECT snapshot FROM netdisk_task_naming WHERE task_id=?1",
        [&task.task_id],
        |r| r.get(0),
    )? {
        Some(raw) => raw,
        None if task.post_id > 0 => {
            freeze_task_naming(conn, &task.task_id, task.post_id)?;
            conn.query_row(
                "SELECT snapshot FROM netdisk_task_naming WHERE task_id=?1",
                [&task.task_id],
                |r| r.get(0),
            )?
        }
        None => bail!("独立网盘任务缺少命名快照"),
    };
    let TaskNaming {
        artist_id,
        artist_name,
        artist_path,
        target_dir,
        post_id,
        title,
        date,
        service,
        user_id,
        import_dir,
        templates,
    } = serde_json::from_str(&raw)?;

    let (artist_id, resolved_artist_name, resolved_artist_path, resolved_target_dir) =
        match artist_id {
            Some(id) => {
                let (name, path) = query_opt(
                    conn,
                    "SELECT COALESCE(name, ''), COALESCE(path, '') FROM artists WHERE id=?1",
                    [id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?
                .unwrap_or((artist_name, artist_path));
                let sub_target = if task.post_id > 0 {
                    conn.query_row(
                        "SELECT s.target_dir FROM kemono_posts p
                         JOIN kemono_subscriptions s ON s.id=p.subscription_id WHERE p.id=?1",
                        [task.post_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                } else {
                    Some(path.clone())
                };
                (id, name, path, sub_target.unwrap_or(target_dir))
            }
            None => {
                let bound: Option<(i64, String, String, String)> = query_opt(
                    conn,
                    "SELECT a.id, COALESCE(a.name, s.user_id), COALESCE(a.path, ''), s.target_dir
                         FROM kemono_posts p
                         JOIN kemono_subscriptions s ON s.id=p.subscription_id
                         JOIN artists a ON a.id=s.artist_id WHERE p.id=?1",
                    [task.post_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                let Some((bound_id, bound_name, bound_path, bound_target)) = bound else {
                    bail!("任务创建时未绑定画师，无法确定入库目录");
                };
                if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    val["artist_id"] = serde_json::json!(bound_id);
                    val["artist_name"] = serde_json::json!(bound_name);
                    val["artist_path"] = serde_json::json!(bound_path);
                    val["target_dir"] = serde_json::json!(bound_target);
                    let _ = conn.execute(
                        "UPDATE netdisk_task_naming SET snapshot=?1 WHERE task_id=?2",
                        params![serde_json::to_string(&val)?, task.task_id],
                    );
                }
                (bound_id, bound_name, bound_path, bound_target)
            }
        };

    let artist = roots.map_to_real(&resolved_artist_path)?;
    let base = if import_dir.trim().is_empty() {
        roots.map_to_real(&resolved_target_dir)?
    } else {
        roots.map_to_real(import_dir.trim())?
    };
    let naming = PostNamingContext::new(
        &resolved_artist_name,
        date.as_deref(),
        Some(&title),
        &post_id,
        Some(&service),
    )
    .with_identity(&user_id, &service);
    let rendered = naming.format_folder_path_with_template(&templates.folder_template);
    let relative = Path::new(&rendered);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        bail!("作品目录模板必须生成相对目录");
    }
    let reserved: Option<String> = query_opt(conn, "SELECT target_path FROM download_publish_jobs
             WHERE engine='netdisk' AND source_job_id=?1 AND manifest_version=?2 ORDER BY id LIMIT 1",
            params![task.task_id, task.manifest_version],
            |r| r.get(0))?;
    let folder = match reserved {
        Some(path) => PathBuf::from(path)
            .parent()
            .ok_or_else(|| anyhow!("入库记录缺少父目录"))?
            .to_path_buf(),
        None => base.join(relative),
    };
    if !folder.starts_with(&artist) || !path_under_authorized_roots(&folder, roots) {
        bail!("入库目录不在该作品的授权画师目录内");
    }
    let names = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let name = source
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("暂存输出缺少有效文件名"))?;
            Ok(
                if FileCategory::from_filename(name) == FileCategory::Image {
                    let ext = source.extension().and_then(|s| s.to_str()).unwrap_or("");
                    naming.format_image_filename_with_name(
                        index,
                        ext,
                        name,
                        &templates.image_template,
                    )
                } else {
                    naming.format_attachment_filename_with_index(
                        name,
                        index,
                        &templates.attachment_template,
                    )
                },
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ImportDestination {
        artist_id,
        artist,
        folder,
        names,
    })
}

fn digest(path: &Path) -> Result<String> {
    blake3_file(path)
}

pub fn import_task(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
    control: &std::sync::Arc<ScanControl>,
) -> Result<i64> {
    import_task_with_mode(conn, task, roots, control, true)
}

pub fn import_task_manual(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
    control: &std::sync::Arc<ScanControl>,
) -> Result<i64> {
    import_task_with_mode(conn, task, roots, control, false)
}

fn lookup_task_artist_id(conn: &Connection, task: &BridgeTask) -> Option<i64> {
    if let Ok(Some(raw)) = query_opt(
        conn,
        "SELECT snapshot FROM netdisk_task_naming WHERE task_id=?1",
        [&task.task_id],
        |r| r.get::<_, String>(0),
    ) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(id) = val
                .get("artist_id")
                .and_then(|v| v.as_i64())
                .filter(|&id| id > 0)
            {
                return Some(id);
            }
        }
    }
    if task.post_id > 0 {
        if let Ok(Some(id)) = query_opt(
            conn,
            "SELECT s.artist_id FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id=p.subscription_id
             WHERE p.id=?1 AND s.artist_id IS NOT NULL",
            [task.post_id],
            |r| r.get::<_, i64>(0),
        ) {
            if id > 0 {
                return Some(id);
            }
        }
    }
    None
}

pub fn import_task_with_mode(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
    control: &std::sync::Arc<ScanControl>,
    automatic: bool,
) -> Result<i64> {
    if task.state != BRIDGE_TASK_SETTLED {
        bail!("任务尚未结算，无法入库");
    }
    let _guard = match lookup_task_artist_id(conn, task) {
        Some(artist_id) => control.try_claim_artist(artist_id),
        None => control.try_claim(),
    }
    .ok_or_else(|| anyhow!("扫描或文件操作正在进行，稍后重试"))?;
    if automatic {
        let settings = load_netdisk_settings(conn)?;
        if !settings.enabled || !settings.auto_import {
            return Ok(task_import_state(conn, task)?.0);
        }
    }
    ensure_schema(conn)?;
    let result = import_inner(conn, task, roots, control, automatic);
    let (linked, total) = task_import_state(conn, task).unwrap_or((0, 0));
    if total > 0 && linked >= total {
        conn.execute(
            "INSERT INTO netdisk_import_status(task_id,error,updated_at,retry_count)
             VALUES(?1,'',strftime('%s','now'),0)
             ON CONFLICT(task_id) DO UPDATE SET error='',updated_at=excluded.updated_at,retry_count=0",
            params![task.task_id],
        )?;
        return Ok(linked);
    }
    let message = result
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    conn.execute(
        "INSERT INTO netdisk_import_status(task_id,error,updated_at,retry_count)
         VALUES(?1,?2,strftime('%s','now'),1)
         ON CONFLICT(task_id) DO UPDATE SET
             error=excluded.error, updated_at=excluded.updated_at,
             retry_count=COALESCE(netdisk_import_status.retry_count,0)+1",
        params![task.task_id, message],
    )?;
    result
}

fn is_multivolume_name(
    name: &str,
    stem: &str,
    stem_names: &HashMap<String, HashSet<String>>,
) -> bool {
    crate::media_type::is_archive_volume_filename(name)
        || stem_names.get(stem).is_some_and(|s| s.len() > 1)
}

fn maybe_cleanup_after_import(conn: &Connection, task: &BridgeTask, roots: &MediaRoots) {
    if load_netdisk_settings(conn).is_ok_and(|s| s.cleanup_after_import) {
        let _ = cleanup_imported_task(conn, task, roots);
    }
}

fn import_inner(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
    control: &ScanControl,
    automatic: bool,
) -> Result<i64> {
    let (linked, total) = task_import_state(conn, task)?;
    if total > 0 && linked >= total {
        maybe_cleanup_after_import(conn, task, roots);
        return Ok(linked);
    }
    let raw: String = conn.query_row(
        "SELECT output_paths FROM pawchive_external_receipts
         WHERE task_id=?1 AND manifest_version=?2 AND settled=1 ORDER BY recorded_at DESC LIMIT 1",
        params![task.task_id, task.manifest_version],
        |r| r.get(0),
    )?;
    let mut paths: Vec<PathBuf> = raw
        .lines()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.len() != task.expected.len() || paths.is_empty() {
        bail!("完成回执的文件数量与任务不符");
    }
    paths.sort();
    let ImportDestination {
        artist_id,
        artist,
        folder,
        names,
    } = destination(conn, task, roots, &paths)?;

    let mut stem_distinct_names: HashMap<String, HashSet<String>> = HashMap::new();
    for name in &names {
        let lower = name.to_ascii_lowercase();
        if crate::media_type::is_archive_volume_filename(name)
            || lower.ends_with(".zip")
            || lower.ends_with(".rar")
            || lower.ends_with(".7z")
        {
            let stem = crate::media_type::strip_archive_volume_suffix(name).to_ascii_lowercase();
            stem_distinct_names.entry(stem).or_default().insert(lower);
        }
    }
    let mut occupied_multivolume_stems: HashSet<String> = HashSet::new();
    for name in &names {
        let stem = crate::media_type::strip_archive_volume_suffix(name).to_ascii_lowercase();
        if is_multivolume_name(name, &stem, &stem_distinct_names) {
            let desired = folder.join(name);
            let occupied_other: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM download_publish_jobs
                 WHERE target_path=?1
                   AND NOT (engine='netdisk' AND source_job_id=?2 AND manifest_version=?3))",
                params![
                    desired.to_string_lossy().as_ref(),
                    task.task_id,
                    task.manifest_version
                ],
                |r| r.get(0),
            )?;
            if occupied_other {
                occupied_multivolume_stems.insert(stem);
            }
        }
    }

    let mut published = Vec::new();
    for (source, name) in paths.into_iter().zip(names) {
        if automatic {
            let settings = load_netdisk_settings(conn)?;
            if !settings.enabled || !settings.auto_import {
                break;
            }
        }
        let identity = source.to_string_lossy();
        let already_ingested: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM download_publish_jobs
             WHERE engine='netdisk' AND source_job_id=?1 AND source_identity=?2
               AND manifest_version=?3 AND stage='ingested')",
            params![task.task_id, identity, task.manifest_version],
            |r| r.get(0),
        )?;
        if already_ingested {
            continue;
        }
        let authorized = path_under_authorized_roots(&source, roots)
            || crate::netdisk::path_in_task_staging_dir(
                conn,
                &task.task_id,
                Some(&task.bridge_id),
                &source,
            )?;
        if !authorized {
            bail!("暂存文件不在授权目录内");
        }
        let meta = std::fs::symlink_metadata(&source)?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() == 0 {
            bail!("暂存输出不是有效普通文件");
        }
        let existing: Option<String> = query_opt(conn, "SELECT target_path FROM download_publish_jobs
                 WHERE engine='netdisk' AND source_job_id=?1 AND source_identity=?2 AND manifest_version=?3",
                params![task.task_id, identity, task.manifest_version],
                |r| r.get(0))?;
        let target = match existing {
            Some(path) => PathBuf::from(path),
            None => {
                let stem =
                    crate::media_type::strip_archive_volume_suffix(&name).to_ascii_lowercase();
                let is_mv_occupied = occupied_multivolume_stems.contains(&stem)
                    && is_multivolume_name(&name, &stem, &stem_distinct_names);
                let desired = folder.join(name);
                let occupied: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM download_publish_jobs WHERE target_path=?1)",
                    [desired.to_string_lossy().as_ref()],
                    |r| r.get(0),
                )?;
                if is_mv_occupied || occupied {
                    let key = if is_mv_occupied {
                        stem.as_str()
                    } else {
                        identity.as_ref()
                    };
                    let suffix =
                        blake3::hash(format!("{}\n{key}", task.task_id).as_bytes()).to_hex();
                    with_stable_suffix(&desired, &suffix[..8])
                } else {
                    desired
                }
            }
        };
        if target.parent() != Some(folder.as_path()) {
            bail!("入库目标已变化，请核对原发布记录");
        }
        let result = publish_completed_file_computing_hash(
            conn,
            &IngestPublishRequest {
                engine: "netdisk",
                source_job_id: &task.task_id,
                manifest_version: task.manifest_version,
                source_identity: &identity,
                source_path: &source,
                expected_length: meta.len(),
                expected_blake3: "",
                target_path: &target,
            },
            roots,
        )?;
        let stat = published_stat_fingerprint(&target).ok();
        published.push((result.job_id, target, result.blake3_hash, stat));
    }
    if !published.is_empty() {
        index_published_files_with_stats(
            conn, roots, control, artist_id, &artist, &folder, published,
        )?;
    }
    let (linked, total) = task_import_state(conn, task)?;
    if total > 0 && linked >= total {
        maybe_cleanup_after_import(conn, task, roots);
    }
    Ok(linked)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PublishedFileStat {
    len: u64,
    mtime_ns: i128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: i128,
}

fn published_stat_fingerprint(path: &Path) -> Result<PublishedFileStat> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        bail!("归位文件不是有效普通文件");
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    Ok(PublishedFileStat {
        len: meta.len(),
        mtime_ns,
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(unix)]
        ctime_ns: (std::os::unix::fs::MetadataExt::ctime(&meta) as i128) * 1_000_000_000
            + (std::os::unix::fs::MetadataExt::ctime_nsec(&meta) as i128),
    })
}

const SKIP_POST_SCAN_REHASH_MIN_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn index_published_files(
    conn: &Connection,
    roots: &MediaRoots,
    control: &ScanControl,
    artist_id: i64,
    artist: &Path,
    folder: &Path,
    published: Vec<(i64, PathBuf, String)>,
) -> Result<()> {
    let entries = published
        .into_iter()
        .map(|(job_id, path, hash)| (job_id, path, hash, None))
        .collect();
    index_published_files_with_stats(conn, roots, control, artist_id, artist, folder, entries)
}

fn index_published_files_with_stats(
    conn: &Connection,
    roots: &MediaRoots,
    control: &ScanControl,
    artist_id: i64,
    artist: &Path,
    folder: &Path,
    published: Vec<(i64, PathBuf, String, Option<PublishedFileStat>)>,
) -> Result<()> {
    for (_, path, hash, pre_verified) in &published {
        if pre_verified.is_none() && digest(path)? != *hash {
            bail!("归位文件校验失败");
        }
    }
    let relative = folder
        .strip_prefix(artist)?
        .to_string_lossy()
        .replace('\\', "/");
    let scan = run_scan_inner(conn, roots, control, Some(artist_id), Some(&relative))?;
    if scan
        .get("phase")
        .and_then(|v| v.as_str())
        .is_some_and(|p| p != "complete")
    {
        bail!("文件已归位，目录扫描尚未完成");
    }
    for (job_id, path, hash, pre_verified) in published {
        let target = path.to_string_lossy().replace('\\', "/");
        let stat_unchanged = pre_verified.is_some_and(|prev| {
            prev.len >= SKIP_POST_SCAN_REHASH_MIN_BYTES
                && published_stat_fingerprint(&path).ok() == Some(prev)
        });
        if !stat_unchanged && digest(&path)? != hash {
            bail!("归位文件校验失败");
        }
        let mut item: Option<i64> = query_opt(
            conn,
            "SELECT id FROM items WHERE file_path=?1 AND missing=0",
            [&target],
            |r| r.get(0),
        )?;
        if item.is_none() {
            if let Some(candidate) = query_opt(
                conn,
                "SELECT id FROM scan_candidates WHERE file_path=?1
                     AND status IN ('pending','candidate') ORDER BY id DESC LIMIT 1",
                [&target],
                |r| r.get::<_, i64>(0),
            )? {
                let response = crate::scan_candidates_write::create_new_item_response_with_roots(
                    conn, roots, candidate,
                )?;
                item = response.get("item_id").and_then(|v| v.as_i64());
            }
        }
        let Some(item) = item else {
            let name = path
                .file_name()
                .map(|v| v.to_string_lossy().to_string())
                .unwrap_or_default();
            if crate::media_type::media_type_for_file(&name).is_none() {
                crate::ingest_publish::mark_job_delivered_unindexed(conn, job_id)?;
                continue;
            }
            bail!("文件已归位，等待媒体索引：{target}");
        };
        mark_job_ingested(conn, job_id, item)?;
    }
    Ok(())
}

/// Clean up staging files and enqueue a JD `remove` command for a fully imported task.
pub fn cleanup_imported_task(
    conn: &Connection,
    task: &BridgeTask,
    roots: &MediaRoots,
) -> Result<()> {
    let (linked, total) = task_import_state(conn, task)?;
    if total == 0 || linked < total {
        return Ok(());
    }
    let existing_remove: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM netdisk_bridge_commands WHERE job_id = ?1 AND action = 'remove')",
        params![task.task_id],
        |r| r.get(0),
    )?;
    if !existing_remove {
        let _ = queue_bridge_command(
            conn,
            &task.bridge_id,
            &task.task_id,
            "remove",
            &serde_json::json!({ "link_ids": [] }),
        );
    }

    let settings = load_netdisk_settings(conn)?;
    let (staging_dir, is_task_folder) = if let Some(submitted_dir) =
        crate::netdisk::task_submitted_staging_dir(conn, &task.task_id)?
    {
        (submitted_dir, true)
    } else if !settings.staging_dir.trim().is_empty() {
        (PathBuf::from(settings.staging_dir.trim()), false)
    } else if let Some(default_staging) = resolve_netdisk_staging_directory(roots) {
        (default_staging, false)
    } else {
        bail!("无法确定暂存目录");
    };
    let Ok(staging_dir_canon) = crate::fs_util::safe_canonicalize(&staging_dir) else {
        return Ok(());
    };
    let mut protected_roots = Vec::new();
    for raw in std::iter::once(settings.staging_dir.trim().to_string())
        .filter(|s| !s.is_empty())
        .chain(resolve_netdisk_staging_directory(roots).map(|p| p.to_string_lossy().into_owned()))
        .chain(roots.allowed_roots())
    {
        if let Ok(c) = crate::fs_util::safe_canonicalize(Path::new(&raw)) {
            protected_roots.push(c);
        }
    }

    let jobs: Vec<(String, String)> = query_vec(conn, "SELECT source_identity, target_path FROM download_publish_jobs
             WHERE engine='netdisk' AND source_job_id=?1 AND manifest_version=?2 AND stage='ingested'", params![task.task_id, task.manifest_version], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;

    let mut parent_dirs = HashSet::new();
    for (source_identity, target_path) in jobs {
        let source = PathBuf::from(&source_identity);
        let target = PathBuf::from(&target_path);
        if !source.exists() || !target.is_file() {
            continue;
        }
        let Ok(source_sym_meta) = std::fs::symlink_metadata(&source) else {
            continue;
        };
        if source_sym_meta.file_type().is_symlink() || !source_sym_meta.is_file() {
            continue;
        }
        let (Ok(source_canon), Ok(target_canon)) = (
            crate::fs_util::safe_canonicalize(&source),
            crate::fs_util::safe_canonicalize(&target),
        ) else {
            continue;
        };
        if !source_canon.starts_with(&staging_dir_canon) || source_canon == target_canon {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(target_meta) = std::fs::metadata(&target) else {
                continue;
            };
            if target_meta.dev() == source_sym_meta.dev()
                && target_meta.ino() == source_sym_meta.ino()
            {
                continue;
            }
        }
        if let Some(parent) = source.parent() {
            parent_dirs.insert(parent.to_path_buf());
        }
        let _ = std::fs::remove_file(&source);
    }

    let mut dirs_to_prune: Vec<PathBuf> = parent_dirs.into_iter().collect();
    dirs_to_prune.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for parent in dirs_to_prune {
        let mut current = Some(parent);
        while let Some(dir) = current {
            let Ok(dir_canon) = crate::fs_util::safe_canonicalize(&dir) else {
                break;
            };
            if !dir_canon.starts_with(&staging_dir_canon) {
                break;
            }
            let at_staging_root = dir_canon == staging_dir_canon;
            if at_staging_root && (!is_task_folder || protected_roots.contains(&dir_canon)) {
                break;
            }
            if std::fs::remove_dir(&dir).is_err() || at_staging_root {
                break;
            }
            current = dir.parent().map(Path::to_path_buf);
        }
    }
    Ok(())
}

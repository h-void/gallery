//! Folder tagging, annotation, and item bundling operations.

use super::*;

// ---------------------------------------------------------------------------
// Folder tags
// ---------------------------------------------------------------------------

pub(super) fn folder_item_ids(conn: &Connection, artist_id: i64, folder: &str) -> Result<Vec<i64>> {
    let artist_path: Option<String> = conn
        .prepare_cached("SELECT path FROM artists WHERE id=?")?
        .query_row(params![artist_id], |r| r.get(0))
        .optional()?;
    let Some(artist_path) = artist_path else {
        return Ok(vec![]);
    };
    let folder = folder.trim().trim_matches('/').replace('\\', "/");
    let mut ids = Vec::new();
    if folder.is_empty() {
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM items WHERE artist_id=? AND missing=0
             AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)",
        )?;
        let rows = stmt.query_map(params![artist_id], |r| r.get::<_, i64>(0))?;
        for row in rows {
            ids.push(row?);
        }
        return Ok(ids);
    }
    // Byte-exact prefix comparison: for POSIX paths (Linux/fnOS `/...`), use
    // an indexed range seek (`file_path >= prefix AND file_path < upper`, where
    // '0' = 0x30 is the next byte after '/' = 0x2F) on covering index
    // `idx_items_artist_active_path`. Windows drive/backslash paths (`C:/...`,
    // `C:\...`, `\\...`) may hold mixed separators across rows, so normalize
    // separators with `replace(...)` on those.
    if artist_path.starts_with('/') && !artist_path.contains('\\') {
        let base = artist_path.trim_end_matches('/');
        let prefix = format!("{base}/{folder}/");
        let upper = format!("{base}/{folder}0");
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM items WHERE artist_id=? AND missing=0
             AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)
             AND file_path >= ? AND file_path < ?",
        )?;
        let rows = stmt.query_map(params![artist_id, prefix, upper], |r| r.get::<_, i64>(0))?;
        for row in rows {
            ids.push(row?);
        }
        return Ok(ids);
    }
    let prefix = {
        let base = artist_path
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string();
        format!("{base}/{folder}/")
    };
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM items WHERE artist_id=? AND missing=0
         AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)
         AND substr(replace(file_path,'\\','/'), 1, length(?)) = ? COLLATE BINARY",
    )?;
    let rows = stmt.query_map(params![artist_id, prefix, prefix], |r| r.get::<_, i64>(0))?;
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

/// Escape SQL LIKE wildcards so folder names (and artist paths) containing
/// `%` or `_` match literally instead of widening the pattern to unrelated
/// items — folder tag writes must never touch the wrong item set.
pub(crate) fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub fn update_folder_tags_response(
    conn: &Connection,
    artist_id: i64,
    folder: &str,
    tag_ids: &[i64],
    mode: &str,
) -> Result<Value> {
    let item_ids = folder_item_ids(conn, artist_id, folder)?;
    if item_ids.is_empty() {
        return Ok(json!({"updated": 0, "item_ids": [], "changed_item_ids": []}));
    }
    let mut result = update_item_tags_response(conn, artist_id, &item_ids, tag_ids, mode)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("item_ids".into(), json!(item_ids));
    }
    Ok(result)
}

pub fn update_folder_tags_by_name_response(
    conn: &Connection,
    artist_id: i64,
    folder: &str,
    tag_names: &[String],
    mode: &str,
) -> Result<Value> {
    let item_ids = folder_item_ids(conn, artist_id, folder)?;
    if item_ids.is_empty() {
        return Ok(json!({
            "updated": 0, "artists": 0, "tags": 0, "propagated": 0,
            "tag_names": tag_names, "item_ids": [], "changed_item_ids": []
        }));
    }
    let mut result = update_item_tags_by_name_response(conn, &item_ids, tag_names, mode)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("item_ids".into(), json!(item_ids));
        obj.insert("tag_names".into(), json!(tag_names));
    }
    Ok(result)
}

#[derive(Debug, serde::Deserialize)]
pub struct FolderAnnotatePayload {
    pub artist_id: i64,
    pub folder: String,
    #[serde(default)]
    pub tag_names: Vec<String>,
    #[serde(default)]
    pub tag_ids: Vec<i64>,
    #[serde(default = "default_mode_add")]
    pub mode: String,
    pub manual_date: Option<String>,
    pub keep_together: Option<bool>,
}

pub(super) fn default_mode_add() -> String {
    "add".into()
}

pub fn annotate_folder_response(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    payload: FolderAnnotatePayload,
) -> Result<Value> {
    let artist_id = payload.artist_id;
    let folder = payload.folder.trim().trim_matches('/').replace('\\', "/");
    if artist_id <= 0 {
        return Err(anyhow!("artist_id must be positive"));
    }
    if folder.is_empty() {
        return Err(anyhow!("folder must not be empty"));
    }
    let item_ids = folder_item_ids(conn, artist_id, &folder)?;
    if item_ids.is_empty() {
        return Err(anyhow!("folder has no items or does not exist"));
    }

    // 1. Update tags if provided (reusing already-fetched `item_ids`)
    if !payload.tag_names.is_empty() {
        update_item_tags_by_name_response(conn, &item_ids, &payload.tag_names, &payload.mode)?;
    } else if !payload.tag_ids.is_empty() {
        update_item_tags_response(conn, artist_id, &item_ids, &payload.tag_ids, &payload.mode)?;
    }

    // 2. Update manual date if provided
    if let Some(ref date_str) = payload.manual_date {
        let trimmed = date_str.trim();
        let date_arg = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        crate::item_dates::update_item_dates_response(conn, artist_id, &item_ids, date_arg)?;
    }

    // 3. Update keep_together if provided
    if let Some(keep) = payload.keep_together {
        crate::folder_archive::ensure_folder_schema(conn)?;
        let existing_snapshot: Option<String> = conn
            .query_row(
                "SELECT format_snapshot FROM folder_rename_plans WHERE artist_id=? AND source_folder=?",
                params![artist_id, folder],
                |r| r.get(0),
            )
            .optional()?;

        let mut snapshot_obj = existing_snapshot
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        snapshot_obj.insert("keep_together".to_string(), json!(keep));
        let new_snapshot_str = serde_json::to_string(&snapshot_obj)?;

        let n = conn.execute(
            "UPDATE folder_rename_plans
             SET format_snapshot=?, plan_kind=CASE WHEN ?=1 THEN 'rename_folder' ELSE plan_kind END,
                 updated_at=?
             WHERE artist_id=? AND source_folder=? AND status NOT IN ('confirmed', 'executed')",
            params![
                new_snapshot_str,
                if keep { 1 } else { 0 },
                now(),
                artist_id,
                folder
            ],
        )?;
        if n == 0 {
            // Insert-or-update under the same lock rule as the UPDATE above:
            // a confirmed or executed plan has already committed to its
            // shape, so the upsert must not rewrite its snapshot either.
            let _ = conn.execute(
                "INSERT INTO folder_rename_plans
                 (artist_id, source_folder, original_folder_name, original_title, format_snapshot, plan_kind, updated_at)
                 VALUES (?, ?, ?, ?, ?, 'rename_folder', ?)
                 ON CONFLICT(artist_id, source_folder) DO UPDATE SET
                     format_snapshot=excluded.format_snapshot, updated_at=excluded.updated_at
                 WHERE folder_rename_plans.status NOT IN ('confirmed', 'executed')",
                params![artist_id, folder, folder, folder, new_snapshot_str, now()],
            );
        }
    }

    // 4. Discover and recompute plans
    crate::folder_archive::auto_discover_artist_folder_plans(conn, artist_id)?;
    crate::folder_archive::recompute_artist_plan_targets(conn, roots, artist_id)?;

    // 5. Query updated plan
    let plan = conn
        .query_row(
            "SELECT id, artist_id, source_folder, target_folder, status, parsed_date,
                    selected_tag_ids, plan_kind, file_count, format_snapshot
             FROM folder_rename_plans
             WHERE artist_id=? AND source_folder=?",
            params![artist_id, folder],
            |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "artist_id": row.get::<_, i64>(1)?,
                    "source_folder": row.get::<_, String>(2)?,
                    "target_folder": row.get::<_, String>(3)?,
                    "status": row.get::<_, String>(4)?,
                    "parsed_date": row.get::<_, String>(5)?,
                    "selected_tag_ids": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap_or(json!([])),
                    "plan_kind": row.get::<_, String>(7)?,
                    "file_count": row.get::<_, i64>(8)?,
                    "format_snapshot": serde_json::from_str::<Value>(&row.get::<_, String>(9)?).unwrap_or(json!({})),
                }))
            },
        )
        .optional()?;

    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "folder": folder,
        "updated_items": item_ids.len(),
        "plan": plan,
    }))
}

#[derive(Debug, serde::Deserialize)]
pub struct BundleItemsPayload {
    pub artist_id: i64,
    pub item_ids: Vec<i64>,
    pub target_folder: String,
}

/// One file move applied by `bundle_items_response`, recorded the moment it
/// happens so a later failure can put every file back where it started.
pub(super) struct BundleMove {
    source: PathBuf,
    dest: PathBuf,
}

pub(super) fn rollback_bundle_moves(moves: &[BundleMove]) {
    for applied in moves.iter().rev() {
        if applied.dest == applied.source {
            continue;
        }
        if let Err(error) =
            crate::media_serve::move_file_exact_no_overwrite(&applied.dest, &applied.source)
        {
            log_warn!(
                "bundle rollback: cannot restore {}: {error}",
                applied.source.display()
            );
        }
    }
}

fn move_bundle_file_no_overwrite(
    src: &Path,
    dest: &Path,
    roots: Option<&MediaRoots>,
) -> std::io::Result<()> {
    match roots.filter(|r| !r.roots.is_empty()) {
        Some(r) => crate::media_serve::move_file_to_authorized_path_no_overwrite(src, dest, r),
        None => crate::media_serve::move_file_exact_no_overwrite(src, dest),
    }
}

pub(super) fn remove_created_bundle_dirs(created: &[PathBuf]) {
    for path in created.iter().rev() {
        if let Err(error) = std::fs::remove_dir(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log_warn!(
                    "bundle: cannot remove newly created directory {}: {error}",
                    path.display()
                );
            }
        }
    }
}

/// Create a bundle destination without following a pre-existing symlink.
/// Every existing component is canonicalized before the next component is
/// created, and only directories created by this call are eligible for cleanup.
pub(super) fn prepare_bundle_target_dir(
    artist_root: &Path,
    target_folder: &str,
) -> Result<PathBuf> {
    let canonical_root = crate::fs_util::safe_canonicalize(artist_root)
        .map_err(|error| anyhow!("cannot resolve artist directory: {error}"))?;
    let mut current = artist_root.to_path_buf();
    let mut created = Vec::new();
    for component in Path::new(target_folder).components() {
        let std::path::Component::Normal(name) = component else {
            return Err(anyhow!("invalid target_folder path"));
        };
        current.push(name);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    remove_created_bundle_dirs(&created);
                    return Err(anyhow!("target folder contains a symlink"));
                }
                let canonical = match crate::fs_util::safe_canonicalize(&current) {
                    Ok(path) => path,
                    Err(error) => {
                        remove_created_bundle_dirs(&created);
                        return Err(error.into());
                    }
                };
                if !canonical.starts_with(&canonical_root) || !canonical.is_dir() {
                    remove_created_bundle_dirs(&created);
                    return Err(anyhow!("target folder must be within artist directory"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(create_error) = std::fs::create_dir(&current) {
                    remove_created_bundle_dirs(&created);
                    return Err(create_error.into());
                }
                created.push(current.clone());
                let canonical = match crate::fs_util::safe_canonicalize(&current) {
                    Ok(path) => path,
                    Err(error) => {
                        remove_created_bundle_dirs(&created);
                        return Err(error.into());
                    }
                };
                if !canonical.starts_with(&canonical_root) || !canonical.is_dir() {
                    remove_created_bundle_dirs(&created);
                    return Err(anyhow!("target folder must be within artist directory"));
                }
            }
            Err(error) => {
                remove_created_bundle_dirs(&created);
                return Err(error.into());
            }
        }
    }
    Ok(current)
}

pub fn bundle_items_response(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    payload: BundleItemsPayload,
) -> Result<Value> {
    let artist_id = payload.artist_id;
    if artist_id <= 0 {
        return Err(anyhow!("artist_id must be positive"));
    }
    if payload.item_ids.is_empty() {
        return Err(anyhow!("item_ids must not be empty"));
    }
    if payload.item_ids.len() as i64 > crate::MAX_BATCH_ITEM_LIMIT {
        return Err(anyhow!("too many item_ids"));
    }
    if payload.item_ids.iter().any(|id| *id <= 0) {
        return Err(anyhow!("item_ids must be positive"));
    }
    let mut sorted_ids = payload.item_ids.clone();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();
    if sorted_ids.len() != payload.item_ids.len() {
        return Err(anyhow!("item_ids must not contain duplicates"));
    }
    // Reuse the shared folder validator: it rejects absolute paths, drive
    // letters, `.` / `..` segments and empty segments. The strict comparison
    // additionally refuses non-canonical spellings (`a//b`) outright instead of
    // silently re-spelling them into a different folder than the caller named.
    let trimmed = payload.target_folder.trim();
    let target_folder = crate::folder_archive::validate_relative_folder(trimmed)
        .map_err(|_| anyhow!("invalid target_folder path"))?;
    if target_folder != trimmed.replace('\\', "/").trim_matches('/') {
        return Err(anyhow!("invalid target_folder path"));
    }

    let artist_path: String = conn
        .query_row(
            "SELECT path FROM artists WHERE id=?",
            params![artist_id],
            |r| r.get(0),
        )
        .map_err(|_| anyhow!("artist not found"))?;

    let artist_real_root = if let Some(r) = roots {
        r.map_to_real(&artist_path)
            .unwrap_or_else(|_| PathBuf::from(&artist_path))
    } else {
        PathBuf::from(&artist_path)
    };

    let target_dir = prepare_bundle_target_dir(&artist_real_root, &target_folder)?;

    let mut moved_count = 0usize;
    let mut skipped = Vec::new();
    let mut applied: Vec<BundleMove> = Vec::new();

    // Files and their rows move together: first move the files on disk while
    // recording every applied move, then apply all SQLite row updates in one
    // short transaction so slow filesystem copies never hold the database write
    // lock. Any failure in either phase puts every moved file back where it
    // started.
    let mut planned_updates: Vec<(i64, String, String)> =
        Vec::with_capacity(payload.item_ids.len());
    let mut real_group_moves: Vec<(String, String)> = Vec::with_capacity(payload.item_ids.len());
    let mut logical_group_moves: Vec<(String, String)> = Vec::with_capacity(payload.item_ids.len());
    let mut affected_folders: HashSet<String> = HashSet::new();
    let leaf_folder_name = target_folder
        .rsplit('/')
        .next()
        .unwrap_or(&target_folder)
        .to_string();
    let outcome = (|| -> Result<()> {
        let mut select_stmt = conn.prepare_cached(
            "SELECT file_path, file_name, COALESCE(folder_name, '') FROM items WHERE id=?1 AND artist_id=?2 AND missing=0",
        )?;
        for item_id in &payload.item_ids {
            let item_opt: Option<(String, String, String)> = select_stmt
                .query_row(params![item_id, artist_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;

            let Some((file_path, file_name, old_folder_name)) = item_opt else {
                continue;
            };

            // A stored file name must be a plain name: separators or dot
            // segments could otherwise steer the destination outside
            // target_dir no matter how the folder itself was validated.
            if file_name.is_empty()
                || file_name == "."
                || file_name == ".."
                || file_name.contains('/')
                || file_name.contains('\\')
            {
                log_warn!("bundle: skipping item {item_id}: unsafe file_name {file_name:?}");
                skipped.push(json!({"item_id": item_id, "reason": "unsafe_file_name"}));
                continue;
            }

            let src_real = if let Some(r) = roots {
                r.map_to_real(&file_path)
                    .unwrap_or_else(|_| PathBuf::from(&file_path))
            } else {
                PathBuf::from(&file_path)
            };

            if !src_real.is_file() {
                skipped.push(json!({"item_id": item_id, "reason": "source_missing"}));
                continue;
            }

            // Atomically move without overwriting an existing file; on
            // `AlreadyExists` advance to numbered suffixes `(1)..(999)` so a
            // concurrent arrival can never be clobbered.
            let direct = target_dir.join(&file_name);
            let (dest_file, final_file_name) = if direct == src_real {
                (direct, file_name.clone())
            } else {
                let stem = Path::new(&file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                let ext = Path::new(&file_name)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| format!(".{}", e))
                    .unwrap_or_default();
                let mut moved_pair = None;
                for idx in 0..1000usize {
                    let candidate_name = if idx == 0 {
                        file_name.clone()
                    } else {
                        format!("{} ({}){}", stem, idx, ext)
                    };
                    let candidate = target_dir.join(&candidate_name);
                    match move_bundle_file_no_overwrite(&src_real, &candidate, roots) {
                        Ok(()) => {
                            applied.push(BundleMove {
                                source: src_real.clone(),
                                dest: candidate.clone(),
                            });
                            moved_pair = Some((candidate, candidate_name));
                            break;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(err) => {
                            return Err(anyhow!("bundle move failed for item {item_id}: {err}"));
                        }
                    }
                }
                match moved_pair {
                    Some(pair) => pair,
                    None => {
                        // Every candidate name is taken: skip the item and
                        // say so. Silently writing onto an existing file
                        // would destroy data the caller never selected.
                        skipped
                            .push(json!({"item_id": item_id, "reason": "target_name_exhausted"}));
                        continue;
                    }
                }
            };

            let new_file_path = format!(
                "{}/{}/{}",
                artist_path.trim_end_matches(['/', '\\']),
                target_folder,
                final_file_name
            );
            if let Some(old_folder) = crate::folder_archive::source_folder_for_item(
                &artist_path,
                &file_path,
                &old_folder_name,
            ) {
                if !old_folder.is_empty() {
                    affected_folders.insert(old_folder);
                }
            }
            affected_folders.insert(target_folder.clone());
            if dest_file != src_real {
                real_group_moves.push((
                    src_real.to_string_lossy().to_string(),
                    dest_file.to_string_lossy().to_string(),
                ));
                logical_group_moves.push((file_path, new_file_path.clone()));
            }
            planned_updates.push((*item_id, new_file_path, final_file_name));
        }
        drop(select_stmt);

        if !planned_updates.is_empty() {
            let tx = conn.unchecked_transaction()?;
            {
                let mut update_stmt = tx.prepare_cached(
                    "UPDATE items SET file_path=?1, file_name=?2, folder_name=?3 WHERE id=?4 AND artist_id=?5",
                )?;
                for (item_id, new_file_path, final_file_name) in &planned_updates {
                    update_stmt.execute(params![
                        new_file_path,
                        final_file_name,
                        &leaf_folder_name,
                        item_id,
                        artist_id
                    ])?;
                    moved_count += 1;
                }
            }
            if !real_group_moves.is_empty() {
                let artist_real_str = artist_real_root.to_string_lossy().to_string();
                crate::pawchive_groups::relocate_groups_in_tx(
                    &tx,
                    &artist_real_str,
                    &real_group_moves,
                    "item_bundle",
                )?;
                if artist_path.replace('\\', "/").trim_end_matches('/')
                    != artist_real_str.replace('\\', "/").trim_end_matches('/')
                {
                    crate::pawchive_groups::relocate_groups_in_tx(
                        &tx,
                        &artist_path,
                        &logical_group_moves,
                        "item_bundle",
                    )?;
                }
            }
            let has_plans_table: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='folder_rename_plans')",
                [],
                |r| r.get(0),
            )?;
            if has_plans_table && !affected_folders.is_empty() {
                let folders: Vec<String> = affected_folders.into_iter().collect();
                for chunk in folders.chunks(500) {
                    crate::folder_archive::invalidate_plans_after_item_date_change(
                        &tx, artist_id, chunk,
                    )?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        rollback_bundle_moves(&applied);
        return Err(error);
    }
    if moved_count > 0 {
        crate::artists::invalidate_artists_cache();
        crate::db::bump_db_write_generation();
    }

    crate::folder_archive::auto_discover_artist_folder_plans(conn, artist_id)?;
    crate::folder_archive::recompute_artist_plan_targets(conn, roots, artist_id)?;

    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "target_folder": target_folder,
        "moved_count": moved_count,
        "skipped": skipped,
    }))
}

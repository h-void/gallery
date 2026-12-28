//! Organization safety primitives (P1-6): archive audit log & transactional undo,
//! safe duplicate artist merge, cross-artist item move, and async cold-storage `.7z` queue.

use std::collections::{hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::archive_ops::{
    compress_source_file_to_7z, find_7z_binary, is_compressible_raw_source_file,
    recycle_compressed_source_file, ColdStoragePackedArchive,
};
use crate::artist_folder_move::{
    path_text as norm_path, remap_path, update_recycle_entries_for_move,
};
use crate::content_hash::{hash_file, DEFAULT_HASH_BUFFER_SIZE};
use crate::db::{
    now_unix_secs, query_opt, query_scalar, query_scalar_opt, query_vec, table_exists_bool,
    utc_now_iso, ClientError,
};
use crate::event_bus::EventBus;
use crate::folder_archive::{
    create_db_backup,
    rename_directory_under_authorized_roots_no_overwrite_expected as rename_dir_nr,
    validate_relative_folder,
};
use crate::fs_util::{display_path, safe_canonicalize};
use crate::media_roots::{normalize_slashes, path_under_authorized_roots, MediaRoots};
use crate::media_serve::{
    move_file_from_authorized_path_no_overwrite as move_file_from_nr,
    move_file_to_authorized_path_no_overwrite as move_file_to_nr, resolve_allowed_path,
};
use crate::pawchive_groups::relocate_groups_in_tx;
use crate::scan::{run_scan_claimed, ScanControl};
use crate::{invalidate_artists_cache, DbPool};

pub const AUDIT_MODE_RENAME_FOLDER: &str = "rename_folder";
pub const AUDIT_MODE_SPLIT_BY_TAG: &str = "split_by_tag";
pub const AUDIT_MODE_CROSS_ARTIST_MOVE: &str = "cross_artist_move";

const MAX_AUDIT_LIST_LIMIT: usize = 200;
const MAX_CROSS_ARTIST_MOVE_ITEMS: usize = 1000;
const MAX_COLD_STORAGE_ASYNC_ITEMS: usize = 200;
const SEVENZ_ASYNC_COMPRESS_TIMEOUT: Duration = Duration::from_secs(600);
const SEVENZ_ASYNC_VERIFY_TIMEOUT: Duration = Duration::from_secs(300);

pub type OrganizeClientError = ClientError;

fn bad_req(msg: impl Into<String>) -> anyhow::Error {
    OrganizeClientError::bad_request(msg).into()
}
fn forbidden(msg: impl Into<String>) -> anyhow::Error {
    OrganizeClientError::forbidden(msg).into()
}
fn not_found(msg: impl Into<String>) -> anyhow::Error {
    OrganizeClientError::not_found(msg).into()
}
fn conflict(msg: impl Into<String>) -> anyhow::Error {
    OrganizeClientError::conflict(msg).into()
}

/// One moved file recorded inside `folder_rename_audit_log.moved_files_json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditMovedFile {
    pub item_id: i64,
    pub from_path: String,
    pub to_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_artist_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_artist_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_folder_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_tag_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdStorageJobRecord {
    pub id: i64,
    pub artist_id: Option<i64>,
    pub item_ids: Vec<i64>,
    pub archive_name: String,
    pub target_archive_path: String,
    pub status: String,
    pub total_files: i64,
    pub processed_files: i64,
    pub bytes_saved: i64,
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct EnqueuedColdStorageTarget {
    pub item_id: i64,
    pub full_path: PathBuf,
    pub artist_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct EnqueuedColdStorageJob {
    pub job: ColdStorageJobRecord,
    pub targets: Vec<EnqueuedColdStorageTarget>,
}

fn artist_ref(id: i64, a: &ResolvedArtist, roots: &MediaRoots) -> Value {
    json!({"id": id, "name": a.name, "path": a.db_path, "display_path": display_path(&a.db_path, roots)})
}

pub fn ensure_organize_extra_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_rename_audit_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT, batch_id TEXT NOT NULL, artist_id INTEGER NOT NULL,
            mode TEXT NOT NULL, source_path TEXT NOT NULL, target_path TEXT NOT NULL,
            moved_files_json TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'applied' CHECK(status IN ('applied','undone','failed')),
            error_message TEXT, created_at TEXT NOT NULL, undone_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_folder_rename_audit_batch ON folder_rename_audit_log(batch_id, id DESC);
        CREATE INDEX IF NOT EXISTS idx_folder_rename_audit_created ON folder_rename_audit_log(created_at DESC, id DESC);
        CREATE TABLE IF NOT EXISTS cold_storage_jobs (
            id INTEGER PRIMARY KEY AUTOINCREMENT, artist_id INTEGER, item_ids_json TEXT NOT NULL,
            archive_name TEXT NOT NULL DEFAULT '', target_archive_path TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'queued' CHECK(status IN ('queued','running','completed','failed')),
            total_files INTEGER NOT NULL DEFAULT 0, processed_files INTEGER NOT NULL DEFAULT 0,
            bytes_saved INTEGER NOT NULL DEFAULT 0, error_message TEXT,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_cold_storage_jobs_status_created ON cold_storage_jobs(status, created_at DESC, id DESC);",
    )
    .context("initialize organize safety & cold storage tables")
}

fn check_exists(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> bool {
    query_scalar::<bool, _>(conn, sql, params).unwrap_or(false)
}

fn path_occupied_on_disk(path: &Path) -> bool {
    path.exists() || fs::symlink_metadata(path).is_ok()
}

fn is_symlink(path: &Path) -> Result<bool> {
    Ok(fs::symlink_metadata(path)?.file_type().is_symlink())
}

fn prefix_upper_bound(prefix: &str) -> String {
    debug_assert!(prefix.ends_with('/'));
    format!("{}0", &prefix[..prefix.len() - 1])
}

fn derive_folder_name_for_artist(artist_path: &str, file_path: &str) -> String {
    let (artist_norm, file) = (normalize_slashes(artist_path), normalize_slashes(file_path));
    let artist = artist_norm.trim_end_matches('/');
    let rel = file
        .strip_prefix(artist)
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(&file);
    Path::new(rel)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

fn db_path_under_artist(artist_path: &str, rel_slash: &str) -> String {
    let base_norm = normalize_slashes(artist_path);
    let base = base_norm.trim_end_matches('/');
    let rel = rel_slash.trim_start_matches('/');
    if rel.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{rel}")
    }
}

fn path_under_dir_canon(path: &Path, dir_canon: &Path) -> bool {
    safe_canonicalize(path).is_ok_and(|canon| canon.starts_with(dir_canon))
}

fn existing_ancestor_under_dir_canon(path: &Path, dir_canon: &Path) -> bool {
    let mut current = Some(path);
    while let Some(c) = current {
        if c.exists() {
            return !is_symlink(c).unwrap_or(true)
                && c.is_dir()
                && path_under_dir_canon(c, dir_canon);
        }
        current = c.parent();
    }
    false
}

/// Create `target_dir` under `root`, rejecting symlinks or escapes outside `root_canon`/`roots`.
fn ensure_dirs_under_root(
    target_dir: &Path,
    root: &Path,
    root_canon: &Path,
    roots: &MediaRoots,
) -> Result<()> {
    if target_dir == root {
        return Ok(());
    }
    let rel = target_dir
        .strip_prefix(root)
        .map_err(|_| forbidden("target directory escapes artist root"))?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        let Component::Normal(segment) = component else {
            return Err(bad_req("target directory has invalid path segment"));
        };
        current.push(segment);
        if !current.exists() {
            match fs::create_dir(&current) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err).context("create target directory"),
            }
        }
        let meta = fs::symlink_metadata(&current)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(forbidden(
                "refusing symlink or non-directory in target path",
            ));
        }
        if !path_under_dir_canon(&current, root_canon)
            || !path_under_authorized_roots(&current, roots)
        {
            return Err(forbidden("target directory escapes authorized media root"));
        }
    }
    Ok(())
}

fn is_harmless_junk_entry(entry_name: &str) -> bool {
    const JUNK: &[&str] = &[
        ".ds_store",
        "thumbs.db",
        "desktop.ini",
        "ehthumbs.db",
        "ehthumbs_vista.db",
        "@eadir",
        "@synoresource",
        "@synoeastream",
        ".spotlight-v100",
        ".trashes",
        ".fseventsd",
    ];
    let lower = entry_name.to_ascii_lowercase();
    JUNK.contains(&lower.as_str()) || lower.starts_with("._")
}

fn directory_is_empty_or_junk(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    let mut junk = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return false };
        if is_harmless_junk_entry(&entry.file_name().to_string_lossy()) {
            junk.push(entry.path());
        } else {
            return false;
        }
    }
    for item in junk {
        let _ = if item.is_dir() {
            fs::remove_dir_all(&item)
        } else {
            fs::remove_file(&item)
        };
    }
    true
}

/// Remove empty (or junk-only) ancestor directories strictly inside `stop_root`.
fn remove_empty_parents_strict(paths: impl IntoIterator<Item = PathBuf>, stop_root: &Path) {
    let Ok(stop_canon) = safe_canonicalize(stop_root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = paths
        .into_iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    dirs.dedup();
    for mut dir in dirs {
        while let Ok(dir_canon) = safe_canonicalize(&dir) {
            if dir_canon == stop_canon
                || !dir_canon.starts_with(&stop_canon)
                || !directory_is_empty_or_junk(&dir)
                || fs::remove_dir(&dir).is_err()
            {
                break;
            }
            let Some(parent) = dir.parent() else { break };
            dir = parent.to_path_buf();
        }
    }
}

fn cleanup_empty_parents_by_root(pairs: impl IntoIterator<Item = (PathBuf, PathBuf)>) {
    let mut by_root: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for (root, path) in pairs {
        by_root.entry(root).or_default().push(path);
    }
    for (root, paths) in by_root {
        remove_empty_parents_strict(paths, &root);
    }
}

fn rollback_authorized_file_moves(
    moved: &[(PathBuf, PathBuf)],
    target_root: &Path,
    roots: &MediaRoots,
) {
    for (orig_src, moved_dst) in moved.iter().rev() {
        let _ = move_file_from_nr(moved_dst, orig_src, roots);
    }
    remove_empty_parents_strict(moved.iter().map(|(_, dst)| dst.clone()), target_root);
}

fn run_file_moves_with_tx<T>(
    conn: &Connection,
    roots: &MediaRoots,
    target: &ResolvedArtist,
    backup_ctx: &str,
    moves: &[(PathBuf, PathBuf)],
    apply_db: impl FnOnce(&Connection) -> Result<T>,
) -> Result<(String, T)> {
    let backup = create_db_backup(conn).context(backup_ctx.to_string())?;
    let mut moved = Vec::with_capacity(moves.len());
    for (src, dst) in moves {
        let step = (|| -> Result<()> {
            if let Some(parent) = dst.parent() {
                ensure_dirs_under_root(parent, &target.root, &target.canon, roots)?;
            }
            move_file_to_nr(src, dst, roots)
                .with_context(|| format!("move file {} -> {}", src.display(), dst.display()))
        })();
        if let Err(err) = step {
            rollback_authorized_file_moves(&moved, &target.root, roots);
            return Err(err);
        }
        moved.push((src.clone(), dst.clone()));
    }
    match apply_db(conn) {
        Ok(out) => Ok((backup, out)),
        Err(err) => {
            rollback_authorized_file_moves(&moved, &target.root, roots);
            Err(err)
        }
    }
}

fn dedup_positive_ids(ids: &[i64], err_msg: &str) -> Result<Vec<i64>> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if id <= 0 {
            return Err(bad_req(err_msg));
        }
        if seen.insert(id) {
            out.push(id);
        }
    }
    Ok(out)
}

fn validate_file_name_only(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || matches!(trimmed, "." | "..") || trimmed.contains(['/', '\\', '\0']) {
        return Err(bad_req("invalid file name"));
    }
    Ok(trimmed)
}

struct ResolvedArtist {
    name: String,
    db_path: String,
    root: PathBuf,
    canon: PathBuf,
}

fn load_artist(conn: &Connection, artist_id: i64) -> Result<(String, String)> {
    query_opt(
        conn,
        "SELECT name, path FROM artists WHERE id = ?1",
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .ok_or_else(|| not_found(format!("artist #{artist_id} not found")))
}

fn resolve_artist_dir(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    require_conflict: Option<bool>,
    label: &str,
) -> Result<ResolvedArtist> {
    let (name, db_path) = load_artist(conn, artist_id)?;
    let root = roots.map_to_real(&db_path)?;
    if let Some(as_conflict) = require_conflict {
        if !root.is_dir() {
            return Err(if as_conflict {
                conflict(format!("{label} directory does not exist"))
            } else {
                forbidden(format!(
                    "{label} directory is missing or outside authorized media roots"
                ))
            });
        }
    }
    if !path_under_authorized_roots(&root, roots) {
        return Err(forbidden(format!(
            "{label} directory is outside authorized media roots"
        )));
    }
    let canon = safe_canonicalize(&root)?;
    Ok(ResolvedArtist {
        name,
        db_path,
        root,
        canon,
    })
}

fn verify_regular_source_file(
    path: &Path,
    dir_canon: &Path,
    roots: &MediaRoots,
    label: &str,
) -> Result<()> {
    if !path.is_file() {
        return Err(conflict(format!("{label} is missing on disk")));
    }
    if is_symlink(path)? {
        return Err(forbidden(format!("refusing symlink {label}")));
    }
    if !path_under_dir_canon(path, dir_canon) || !path_under_authorized_roots(path, roots) {
        return Err(forbidden(format!("{label} escapes authorized media roots")));
    }
    Ok(())
}

fn find_active_item_at_paths(
    conn: &Connection,
    exclude_id: Option<i64>,
    p1: &str,
    p2: &str,
) -> Result<Option<i64>> {
    query_scalar_opt(
        conn,
        "SELECT id FROM items
         WHERE (?1 IS NULL OR id != ?1) AND COALESCE(missing, 0) = 0 AND file_path IN (?2, ?3)
         LIMIT 1",
        params![exclude_id, p1, p2],
    )
}

fn load_item_tag_names(conn: &Connection, item_id: i64) -> Result<Vec<String>> {
    query_vec(
        conn,
        "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
         WHERE it.item_id = ?1 ORDER BY t.id ASC",
        params![item_id],
        |r| r.get(0),
    )
}

fn relocate_groups_by_root<'a>(
    tx: &Transaction<'_>,
    entries: impl IntoIterator<Item = (&'a Path, String, String)>,
    reason: &str,
) -> Result<()> {
    let mut by_root: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (root, from, to) in entries {
        by_root
            .entry(root.to_string_lossy().to_string())
            .or_default()
            .push((from, to));
    }
    for (root, pairs) in by_root {
        relocate_groups_in_tx(tx, &root, &pairs, reason)?;
    }
    Ok(())
}

/// Remap an item's `item_tags` via `COLLATE BINARY`, inserting target tags BEFORE deleting old ones.
fn remap_item_tags_binary_in_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    from_artist_id: i64,
    to_artist_id: i64,
    tag_names: &[String],
) -> Result<()> {
    for tag_name in tag_names {
        let target_tag_id = match query_scalar_opt::<i64, _>(
            tx,
            "SELECT id FROM tags WHERE artist_id = ?1 AND name COLLATE BINARY = ?2",
            params![to_artist_id, tag_name],
        )? {
            Some(id) => id,
            None => {
                tx.execute(
                    "INSERT INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, 0)",
                    params![to_artist_id, tag_name],
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.execute(
            "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
            params![item_id, target_tag_id],
        )?;
    }
    if from_artist_id != to_artist_id {
        tx.execute(
            "DELETE FROM item_tags
             WHERE item_id = ?1 AND tag_id IN (SELECT id FROM tags WHERE artist_id = ?2)",
            params![item_id, from_artist_id],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. Archive Audit Log & Full Undo (including split_by_tag & cross_artist_move)
// ---------------------------------------------------------------------------

pub fn record_archive_audit_in_tx(
    tx: &Transaction<'_>,
    batch_id: &str,
    artist_id: i64,
    mode: &str,
    source_path: &str,
    target_path: &str,
    moved_files: &[AuditMovedFile],
) -> Result<i64> {
    tx.execute(
        "INSERT INTO folder_rename_audit_log
         (batch_id, artist_id, mode, source_path, target_path, moved_files_json, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'applied', ?7)",
        params![
            batch_id,
            artist_id,
            mode,
            normalize_slashes(source_path),
            normalize_slashes(target_path),
            serde_json::to_string(moved_files)?,
            utc_now_iso(),
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

#[derive(Serialize)]
struct AuditEntry {
    id: i64,
    artist_id: i64,
    mode: String,
    source_path: String,
    target_path: String,
    file_count: usize,
    moved_files: Vec<AuditMovedFile>,
    status: String,
    error_message: Option<String>,
    created_at: String,
    undone_at: Option<String>,
    #[serde(skip)]
    raw_moved_files_json: String,
}

impl AuditEntry {
    fn load_batch(conn: &Connection, batch_id: &str, desc: bool) -> Result<Vec<Self>> {
        let order = if desc { "DESC" } else { "ASC" };
        query_vec(
            conn,
            &format!(
                "SELECT id, artist_id, mode, source_path, target_path,
                        moved_files_json, status, error_message, created_at, undone_at
                 FROM folder_rename_audit_log WHERE batch_id = ?1 ORDER BY id {order}"
            ),
            params![batch_id],
            |r| {
                let raw: String = r.get(5)?;
                let moved_files: Vec<AuditMovedFile> =
                    serde_json::from_str(&raw).unwrap_or_default();
                Ok(Self {
                    id: r.get(0)?,
                    artist_id: r.get(1)?,
                    mode: r.get(2)?,
                    source_path: r.get(3)?,
                    target_path: r.get(4)?,
                    file_count: moved_files.len(),
                    moved_files,
                    status: r.get(6)?,
                    error_message: r.get(7)?,
                    created_at: r.get(8)?,
                    undone_at: r.get(9)?,
                    raw_moved_files_json: raw,
                })
            },
        )
    }
}

pub fn list_archive_audit_batches(conn: &Connection, limit: usize) -> Result<Value> {
    if !table_exists_bool(conn, "folder_rename_audit_log") {
        return Ok(json!({"ok": true, "batches": [], "total": 0}));
    }
    let batch_ids: Vec<String> = query_vec(
        conn,
        "SELECT batch_id FROM folder_rename_audit_log GROUP BY batch_id ORDER BY MAX(id) DESC LIMIT ?1",
        params![limit.clamp(1, MAX_AUDIT_LIST_LIMIT) as i64],
        |r| r.get(0),
    )?;
    if batch_ids.is_empty() {
        return Ok(json!({"ok": true, "batches": [], "total": 0}));
    }

    let mut artist_names: HashMap<i64, String> = HashMap::new();
    let mut batches = Vec::with_capacity(batch_ids.len());
    for batch_id in batch_ids {
        let entries = AuditEntry::load_batch(conn, &batch_id, false)?;
        if entries.is_empty() {
            continue;
        }
        let aid = entries[0].artist_id;
        if let Entry::Vacant(e) = artist_names.entry(aid) {
            let name = query_scalar_opt::<String, _>(
                conn,
                "SELECT name FROM artists WHERE id = ?1",
                [aid],
            )?
            .unwrap_or_default();
            e.insert(name);
        }
        let modes: BTreeSet<&str> = entries.iter().map(|e| e.mode.as_str()).collect();
        let statuses: BTreeSet<&str> = entries.iter().map(|e| e.status.as_str()).collect();
        let can_undo = entries.iter().any(|e| e.status == "applied");
        let file_count: usize = entries.iter().map(|e| e.file_count).sum();
        let undone_at = entries.iter().rev().find_map(|e| e.undone_at.as_deref());
        let mode = if modes.len() == 1 {
            modes.into_iter().next().unwrap_or("unknown")
        } else {
            "mixed"
        };
        let status = if statuses.len() == 1 {
            statuses.into_iter().next().unwrap_or("applied")
        } else if can_undo {
            "partial"
        } else {
            "undone"
        };
        batches.push(json!({
            "batch_id": batch_id, "artist_id": aid, "artist_name": artist_names[&aid],
            "mode": mode, "status": status, "can_undo": can_undo,
            "entry_count": entries.len(), "file_count": file_count,
            "created_at": entries[0].created_at, "undone_at": undone_at, "entries": entries,
        }));
    }
    let total: i64 = query_scalar(
        conn,
        "SELECT COUNT(DISTINCT batch_id) FROM folder_rename_audit_log",
        [],
    )?;
    Ok(json!({"ok": true, "batches": batches, "total": total}))
}

enum PlannedUndoAction {
    RenameFolder {
        audit_id: i64,
        artist_id: i64,
        artist: ResolvedArtist,
        source_db: String,
        target_db: String,
        source_real: PathBuf,
        target_real: PathBuf,
        moved_count: usize,
    },
    MoveFiles {
        audit_id: i64,
        mode: String,
        files: Vec<PlannedFileUndo>,
    },
}

struct PlannedFileUndo {
    item_id: i64,
    from_artist_id: i64,
    from_artist: ResolvedArtist,
    to_artist_id: i64,
    to_artist_root: PathBuf,
    from_db: String,
    to_db: String,
    from_real: PathBuf,
    to_real: PathBuf,
    from_folder_name: Option<String>,
    from_tag_names: Option<Vec<String>>,
}

enum CompletedDiskUndo {
    RenamedDir(PathBuf, PathBuf),
    MovedFile(PathBuf, PathBuf),
}

fn check_undo_dest(
    conn: &Connection,
    roots: &MediaRoots,
    dest_real: &Path,
    dest_db: &str,
    artist_canon: &Path,
    exclude_item_id: Option<i64>,
    claimed: &mut HashSet<String>,
) -> Result<()> {
    if path_occupied_on_disk(dest_real) {
        return Err(conflict(format!(
            "original path is already occupied: {dest_db}"
        )));
    }
    let parent = dest_real.parent().unwrap_or(dest_real);
    if !existing_ancestor_under_dir_canon(parent, artist_canon)
        || !path_under_authorized_roots(dest_real, roots)
    {
        return Err(forbidden(
            "original path escapes artist root or authorized media roots",
        ));
    }
    let dest_str = norm_path(dest_real);
    if let Some(item_id) = exclude_item_id {
        if find_active_item_at_paths(conn, Some(item_id), dest_db, &dest_str)?.is_some() {
            return Err(conflict(format!(
                "another active item already occupies {dest_db}"
            )));
        }
    }
    if !claimed.insert(dest_str.to_ascii_lowercase()) {
        return Err(conflict("duplicate undo destination detected in batch"));
    }
    Ok(())
}

fn plan_rename_folder_undo(
    conn: &Connection,
    roots: &MediaRoots,
    row: &AuditEntry,
    claimed: &mut HashSet<String>,
) -> Result<PlannedUndoAction> {
    let artist = resolve_artist_dir(conn, roots, row.artist_id, Some(false), "artist")?;
    let (source_real, target_real) = (
        roots.map_to_real(&row.source_path)?,
        roots.map_to_real(&row.target_path)?,
    );
    if !target_real.is_dir() {
        return Err(conflict(format!(
            "archived target folder no longer exists: {}",
            row.target_path
        )));
    }
    if is_symlink(&target_real)? {
        return Err(forbidden("refusing to undo symlink target folder"));
    }
    let target_canon = safe_canonicalize(&target_real)?;
    if target_canon == artist.canon
        || !target_canon.starts_with(&artist.canon)
        || !path_under_authorized_roots(&target_real, roots)
    {
        return Err(forbidden(
            "target folder escapes artist directory or authorized media roots",
        ));
    }
    check_undo_dest(
        conn,
        roots,
        &source_real,
        &row.source_path,
        &artist.canon,
        None,
        claimed,
    )?;
    Ok(PlannedUndoAction::RenameFolder {
        audit_id: row.id,
        artist_id: row.artist_id,
        artist,
        source_db: normalize_slashes(&row.source_path),
        target_db: normalize_slashes(&row.target_path),
        source_real,
        target_real,
        moved_count: row.file_count,
    })
}

fn plan_move_files_undo(
    conn: &Connection,
    roots: &MediaRoots,
    row: &AuditEntry,
    claimed: &mut HashSet<String>,
) -> Result<PlannedUndoAction> {
    let moved_files: Vec<AuditMovedFile> =
        serde_json::from_str(&row.raw_moved_files_json).context("parse moved_files_json")?;
    if moved_files.is_empty() {
        return Err(bad_req("audit entry has no recorded moved files to undo"));
    }
    let mut planned = Vec::with_capacity(moved_files.len());
    for file in moved_files {
        let from_artist_id = file.from_artist_id.unwrap_or(row.artist_id);
        let to_artist_id = file.to_artist_id.unwrap_or(row.artist_id);
        let from_artist =
            resolve_artist_dir(conn, roots, from_artist_id, Some(false), "original artist")?;
        let to_artist = resolve_artist_dir(conn, roots, to_artist_id, None, "current artist")?;
        let (from_real, to_real) = (
            roots.map_to_real(&file.from_path)?,
            roots.map_to_real(&file.to_path)?,
        );
        verify_regular_source_file(
            &to_real,
            &to_artist.canon,
            roots,
            &format!("archived file {}", file.to_path),
        )?;
        check_undo_dest(
            conn,
            roots,
            &from_real,
            &file.from_path,
            &from_artist.canon,
            Some(file.item_id),
            claimed,
        )?;
        planned.push(PlannedFileUndo {
            item_id: file.item_id,
            from_artist_id,
            from_artist,
            to_artist_id,
            to_artist_root: to_artist.root,
            from_db: normalize_slashes(&file.from_path),
            to_db: normalize_slashes(&file.to_path),
            from_real,
            to_real,
            from_folder_name: file.from_folder_name,
            from_tag_names: file.from_tag_names,
        });
    }
    Ok(PlannedUndoAction::MoveFiles {
        audit_id: row.id,
        mode: row.mode.clone(),
        files: planned,
    })
}

fn execute_disk_undos(
    actions: &[PlannedUndoAction],
    roots: &MediaRoots,
    done: &mut Vec<CompletedDiskUndo>,
) -> Result<()> {
    use CompletedDiskUndo::*;
    use PlannedUndoAction::*;
    for action in actions {
        match action {
            RenameFolder {
                artist,
                source_real,
                target_real,
                ..
            } => {
                if let Some(p) = source_real.parent() {
                    ensure_dirs_under_root(p, &artist.root, &artist.canon, roots)?;
                }
                rename_dir_nr(target_real, source_real, roots, None).with_context(|| {
                    format!(
                        "rename directory back {} -> {}",
                        target_real.display(),
                        source_real.display()
                    )
                })?;
                done.push(RenamedDir(source_real.clone(), target_real.clone()));
            }
            MoveFiles { files, .. } => {
                for f in files.iter().rev() {
                    if let Some(p) = f.from_real.parent() {
                        ensure_dirs_under_root(
                            p,
                            &f.from_artist.root,
                            &f.from_artist.canon,
                            roots,
                        )?;
                    }
                    move_file_to_nr(&f.to_real, &f.from_real, roots).with_context(|| {
                        format!(
                            "move file back {} -> {}",
                            f.to_real.display(),
                            f.from_real.display()
                        )
                    })?;
                    done.push(MovedFile(f.from_real.clone(), f.to_real.clone()));
                }
            }
        }
    }
    Ok(())
}

fn rollback_disk_undos(completed: &[CompletedDiskUndo], roots: &MediaRoots) -> Result<()> {
    use CompletedDiskUndo::*;
    let mut failures = Vec::new();
    for step in completed.iter().rev() {
        let (cur, prev, res) = match step {
            RenamedDir(c, p) => (
                c,
                p,
                rename_dir_nr(c, p, roots, None).map_err(anyhow::Error::from),
            ),
            MovedFile(c, p) => (
                c,
                p,
                move_file_from_nr(c, p, roots).map_err(anyhow::Error::from),
            ),
        };
        if let Err(err) = res {
            failures.push(format!("{} -> {}: {err}", cur.display(), prev.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join("; "))
    }
}

fn apply_undo_db_in_tx(
    conn: &Connection,
    actions: &[PlannedUndoAction],
    undone_at: &str,
) -> Result<(usize, usize)> {
    use PlannedUndoAction::*;
    let tx = crate::db::begin_immediate_tx(conn)?;
    let (mut restored_items, mut restored_files) = (0usize, 0usize);
    for action in actions {
        let audit_id = match action {
            RenameFolder {
                audit_id,
                artist_id,
                artist,
                source_db,
                target_db,
                source_real,
                target_real,
                moved_count,
            } => {
                let (t_real, s_real) = (norm_path(target_real), norm_path(source_real));
                let pairs: &[(&str, &str)] = if target_db == &t_real {
                    &[(&t_real, &s_real)]
                } else {
                    &[(&t_real, &s_real), (target_db, source_db)]
                };
                let updated = update_folder_paths_in_tx(&tx, *artist_id, &artist.db_path, pairs)?;
                restored_items += updated as usize;
                restored_files += (*moved_count).max(updated as usize);
                for &(src, dst) in pairs {
                    update_recycle_entries_for_move(&tx, *artist_id, src, dst)?;
                }
                relocate_groups_in_tx(
                    &tx,
                    &artist.root.to_string_lossy(),
                    &[(t_real, s_real)],
                    "folder_rename_audit_undo",
                )?;
                *audit_id
            }
            MoveFiles {
                audit_id,
                mode,
                files,
            } => {
                for f in files {
                    let folder = f.from_folder_name.clone().unwrap_or_else(|| {
                        derive_folder_name_for_artist(&f.from_artist.db_path, &f.from_db)
                    });
                    tx.execute(
                        "UPDATE items SET artist_id = ?1, file_path = ?2, folder_name = ?3
                         WHERE id = ?4 AND COALESCE(missing, 0) = 0",
                        params![f.from_artist_id, &f.from_db, &folder, f.item_id],
                    )?;
                    if mode == AUDIT_MODE_CROSS_ARTIST_MOVE && f.from_artist_id != f.to_artist_id {
                        let tags = match f.from_tag_names {
                            Some(ref saved) => saved.clone(),
                            None => load_item_tag_names(&tx, f.item_id)?,
                        };
                        remap_item_tags_binary_in_tx(
                            &tx,
                            f.item_id,
                            f.to_artist_id,
                            f.from_artist_id,
                            &tags,
                        )?;
                    }
                    restored_items += 1;
                    restored_files += 1;
                }
                relocate_groups_by_root(
                    &tx,
                    files.iter().map(|f| {
                        (
                            f.to_artist_root.as_path(),
                            f.to_db.clone(),
                            f.from_db.clone(),
                        )
                    }),
                    &format!("{mode}_undo"),
                )?;
                *audit_id
            }
        };
        tx.execute(
            "UPDATE folder_rename_audit_log SET status = 'undone', undone_at = ?1, error_message = NULL
             WHERE id = ?2 AND status = 'applied'",
            params![undone_at, audit_id],
        )?;
    }
    tx.commit()?;
    Ok((restored_items, restored_files))
}

/// Undo a previously applied archive or cross-artist move batch atomically.
pub fn undo_archive_audit_batch(
    conn: &Connection,
    roots: &MediaRoots,
    batch_id: &str,
) -> Result<Value> {
    let batch_id = batch_id.trim();
    if batch_id.is_empty() || batch_id.len() > 128 {
        return Err(bad_req("invalid batch_id"));
    }
    ensure_organize_extra_tables(conn)?;

    let rows = AuditEntry::load_batch(conn, batch_id, true)?;
    if rows.is_empty() {
        return Err(not_found("audit batch not found"));
    }
    let applied: Vec<AuditEntry> = rows.into_iter().filter(|r| r.status == "applied").collect();
    if applied.is_empty() {
        return Err(conflict(
            "audit batch has already been undone or has no applied entries",
        ));
    }

    let mut actions = Vec::with_capacity(applied.len());
    let mut claimed = HashSet::new();
    for row in &applied {
        actions.push(match row.mode.as_str() {
            AUDIT_MODE_RENAME_FOLDER => plan_rename_folder_undo(conn, roots, row, &mut claimed)?,
            AUDIT_MODE_SPLIT_BY_TAG | AUDIT_MODE_CROSS_ARTIST_MOVE => {
                plan_move_files_undo(conn, roots, row, &mut claimed)?
            }
            other => {
                return Err(bad_req(format!(
                    "undo is not supported for audit mode '{other}'"
                )))
            }
        });
    }

    let backup = create_db_backup(conn).context("create online backup before audit undo")?;
    let mut completed = Vec::new();
    let rollback_on =
        |phase: &str, err: anyhow::Error, done: &[CompletedDiskUndo]| -> anyhow::Error {
            match rollback_disk_undos(done, roots) {
                Ok(()) => err,
                Err(rb) => anyhow!("{phase} failed ({err}); rollback also failed ({rb})"),
            }
        };
    if let Err(err) = execute_disk_undos(&actions, roots, &mut completed) {
        return Err(rollback_on("undo filesystem step", err, &completed));
    }
    let undone_at = utc_now_iso();
    let (restored_items, restored_files) = apply_undo_db_in_tx(conn, &actions, &undone_at)
        .map_err(|err| rollback_on("undo DB commit", err, &completed))?;

    for action in &actions {
        match action {
            PlannedUndoAction::RenameFolder {
                artist,
                target_real,
                ..
            } => {
                remove_empty_parents_strict([target_real.clone()], &artist.root);
            }
            PlannedUndoAction::MoveFiles { files, .. } => {
                cleanup_empty_parents_by_root(
                    files
                        .iter()
                        .map(|f| (f.to_artist_root.clone(), f.to_real.clone())),
                );
            }
        }
    }
    invalidate_artists_cache();
    Ok(json!({
        "ok": true, "batch_id": batch_id, "backup": backup, "undone_entries": actions.len(),
        "restored_files": restored_files, "restored_items": restored_items, "undone_at": undone_at,
    }))
}

fn update_folder_paths_in_tx(
    tx: &Transaction<'_>,
    artist_id: i64,
    artist_path: &str,
    pairs: &[(&str, &str)],
) -> Result<i64> {
    let (mut seen_ids, mut updated) = (HashSet::new(), 0i64);
    for &(src_base, dst_base) in pairs {
        let (src, dst) = (
            src_base.trim_end_matches('/'),
            dst_base.trim_end_matches('/'),
        );
        let prefix = format!("{src}/");
        let rows: Vec<(i64, String)> = query_vec(
            tx,
            "SELECT id, file_path FROM items WHERE artist_id = ?1 AND (file_path = ?2 OR (file_path >= ?3 AND file_path < ?4))",
            params![artist_id, src, &prefix, prefix_upper_bound(&prefix)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        for (item_id, old_path) in rows {
            if !seen_ids.insert(item_id) {
                continue;
            }
            let Some(new_path) = remap_path(&old_path, src, dst) else {
                continue;
            };
            let folder = derive_folder_name_for_artist(artist_path, &new_path);
            tx.execute(
                "UPDATE items SET file_path = ?1, folder_name = ?2 WHERE id = ?3",
                params![new_path, folder, item_id],
            )?;
            updated += 1;
        }
    }
    Ok(updated)
}

// ---------------------------------------------------------------------------
// 2A. Safe Duplicate Artist Merge (Preview + Execute)
// ---------------------------------------------------------------------------

struct ArtistMergeFilePlan {
    item_id: i64,
    source_db: String,
    source_real: PathBuf,
    target_db: String,
    target_real: PathBuf,
    new_file_name: String,
    resolution: MergeFileResolution,
    content_hash: Option<String>,
    existing_target_item_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeFileResolution {
    DirectMove,
    RenameWithSuffix,
    SkipSameHash,
}

impl MergeFileResolution {
    fn as_str(self) -> &'static str {
        match self {
            Self::DirectMove => "move",
            Self::RenameWithSuffix => "rename_with_suffix",
            Self::SkipSameHash => "skip_same_hash",
        }
    }
}

struct PreparedArtistMerge {
    source_artist_id: i64,
    source: ResolvedArtist,
    target_artist_id: i64,
    target: ResolvedArtist,
    files: Vec<ArtistMergeFilePlan>,
    source_tags: Vec<(i64, String, i64)>,
    warnings: Vec<String>,
}

fn allocate_non_colliding_path(
    conn: &Connection,
    target: &ResolvedArtist,
    dir: &Path,
    orig_name: &str,
    claimed: &mut HashSet<String>,
) -> Result<(PathBuf, String, String)> {
    let p = Path::new(orig_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    for idx in 1..=10_000usize {
        let name = if ext.is_empty() {
            format!("{stem}_conflict_{idx}")
        } else {
            format!("{stem}_conflict_{idx}.{ext}")
        };
        let real = dir.join(&name);
        let real_str = norm_path(&real);
        let rel = real
            .strip_prefix(&target.root)
            .map(norm_path)
            .unwrap_or_else(|_| name.clone());
        let db = db_path_under_artist(&target.db_path, &rel);
        let key = real_str.to_ascii_lowercase();
        if path_occupied_on_disk(&real)
            || claimed.contains(&key)
            || find_active_item_at_paths(conn, None, &db, &real_str)?.is_some()
        {
            continue;
        }
        claimed.insert(key);
        return Ok((real, db, name));
    }
    bail!("could not allocate conflict-free target filename for {orig_name}")
}

fn prepare_artist_merge(
    conn: &Connection,
    roots: &MediaRoots,
    source_artist_id: i64,
    target_artist_id: i64,
) -> Result<PreparedArtistMerge> {
    use MergeFileResolution::*;
    if source_artist_id <= 0 || target_artist_id <= 0 {
        return Err(bad_req(
            "source_artist_id and target_artist_id must be positive integers",
        ));
    }
    if source_artist_id == target_artist_id {
        return Err(bad_req(
            "source_artist_id and target_artist_id must be different",
        ));
    }
    let source = resolve_artist_dir(conn, roots, source_artist_id, Some(true), "source artist")?;
    let target = resolve_artist_dir(conn, roots, target_artist_id, Some(true), "target artist")?;
    if source.canon == target.canon
        || source.canon.starts_with(&target.canon)
        || target.canon.starts_with(&source.canon)
    {
        return Err(conflict(
            "source and target artist directories overlap or are nested",
        ));
    }

    let source_items: Vec<(i64, String, String, String, String)> = query_vec(
        conn,
        "SELECT id, file_path, file_name, content_hash, hash_status
         FROM items WHERE artist_id = ?1 AND COALESCE(missing, 0) = 0 ORDER BY id ASC",
        [source_artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;

    let (mut files, mut claimed_lower, mut warnings) = (
        Vec::with_capacity(source_items.len()),
        HashSet::new(),
        Vec::new(),
    );
    for (item_id, source_db, file_name, db_hash, hash_status) in source_items {
        let source_real = roots.map_to_real(&source_db)?;
        if !source_real.is_file() {
            warnings.push(format!("source item #{item_id} missing on disk; skipped"));
            continue;
        }
        if is_symlink(&source_real)? {
            return Err(forbidden(format!(
                "refusing symlink source file for item #{item_id}"
            )));
        }
        if !path_under_authorized_roots(&source_real, roots) {
            return Err(forbidden(format!(
                "source item #{item_id} is outside authorized media roots"
            )));
        }
        let rel = safe_canonicalize(&source_real)?
            .strip_prefix(&source.canon)
            .map(Path::to_path_buf)
            .map_err(|_| {
                forbidden(format!(
                    "file escapes source artist directory: {}",
                    source_real.display()
                ))
            })?;
        let target_real = target.root.join(&rel);
        let real_str = norm_path(&target_real);
        let target_db = db_path_under_artist(&target.db_path, &norm_path(&rel));
        let disk_exists = path_occupied_on_disk(&target_real);
        let db_existing = find_active_item_at_paths(conn, Some(item_id), &target_db, &real_str)?;
        let done_hash = (hash_status == "done" && !db_hash.is_empty()).then_some(db_hash);

        let mut plan = ArtistMergeFilePlan {
            item_id,
            source_db: normalize_slashes(&source_db),
            source_real,
            target_db,
            target_real,
            new_file_name: file_name,
            resolution: DirectMove,
            content_hash: done_hash.clone(),
            existing_target_item_id: None,
        };
        if disk_exists
            || db_existing.is_some()
            || !claimed_lower.insert(real_str.to_ascii_lowercase())
        {
            let same_hash = if disk_exists && plan.target_real.is_file() {
                let src_h = match done_hash {
                    Some(h) => h,
                    None => hash_file(&plan.source_real, DEFAULT_HASH_BUFFER_SIZE)?,
                };
                src_h
                    .eq_ignore_ascii_case(&hash_file(&plan.target_real, DEFAULT_HASH_BUFFER_SIZE)?)
                    .then_some(src_h)
            } else {
                None
            };
            if let Some(h) = same_hash {
                plan.resolution = SkipSameHash;
                plan.content_hash = Some(h);
                plan.existing_target_item_id = db_existing;
            } else {
                let parent = plan.target_real.parent().unwrap_or(&target.root);
                let (r, d, n) = allocate_non_colliding_path(
                    conn,
                    &target,
                    parent,
                    &plan.new_file_name,
                    &mut claimed_lower,
                )?;
                (
                    plan.target_real,
                    plan.target_db,
                    plan.new_file_name,
                    plan.resolution,
                    plan.content_hash,
                ) = (r, d, n, RenameWithSuffix, None);
            }
        }
        files.push(plan);
    }

    let source_tags = query_vec(
        conn,
        "SELECT id, name, sort_order FROM tags WHERE artist_id = ?1 ORDER BY id ASC",
        [source_artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(PreparedArtistMerge {
        source_artist_id,
        source,
        target_artist_id,
        target,
        files,
        source_tags,
        warnings,
    })
}

pub fn preview_artist_merge(
    conn: &Connection,
    roots: &MediaRoots,
    source_artist_id: i64,
    target_artist_id: i64,
) -> Result<Value> {
    use MergeFileResolution::*;
    let plan = prepare_artist_merge(conn, roots, source_artist_id, target_artist_id)?;
    let same_hash_skip_count = plan
        .files
        .iter()
        .filter(|f| f.resolution == SkipSameHash)
        .count();
    let renamed_conflict_count = plan
        .files
        .iter()
        .filter(|f| f.resolution == RenameWithSuffix)
        .count();
    let sample_conflicts: Vec<Value> = plan
        .files
        .iter()
        .filter(|f| f.resolution != DirectMove)
        .take(50)
        .map(|f| json!({
            "item_id": f.item_id, "source_path": f.source_db, "planned_target_path": f.target_db,
            "new_file_name": f.new_file_name, "resolution": f.resolution.as_str(),
        }))
        .collect();

    let mut dst_tags: HashSet<String> = query_vec(
        conn,
        "SELECT name FROM tags WHERE artist_id = ?1",
        [target_artist_id],
        |r| r.get::<_, String>(0),
    )?
    .into_iter()
    .map(|n| n.to_lowercase())
    .collect();
    let tags_to_create = plan
        .source_tags
        .iter()
        .filter(|(_, n, _)| dst_tags.insert(n.to_lowercase()))
        .count();
    let tags_reused = plan.source_tags.len() - tags_to_create;
    let (links_total, links_new): (i64, i64) = if table_exists_bool(conn, "artist_profile_links") {
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN NOT EXISTS (
                 SELECT 1 FROM artist_profile_links d WHERE d.artist_id = ?2 AND d.kind = s.kind AND d.url = s.url
             ) THEN 1 ELSE 0 END), 0)
             FROM artist_profile_links s WHERE s.artist_id = ?1",
            params![source_artist_id, target_artist_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    } else {
        (0, 0)
    };
    let has_cover = |aid: i64| {
        check_exists(
            conn,
            "SELECT EXISTS(SELECT 1 FROM artist_covers WHERE artist_id = ?1)",
            [aid],
        )
    };
    let will_transfer_cover = table_exists_bool(conn, "artist_covers")
        && has_cover(source_artist_id)
        && !has_cover(target_artist_id);

    Ok(json!({
        "ok": true,
        "source_artist": artist_ref(plan.source_artist_id, &plan.source, roots),
        "target_artist": artist_ref(plan.target_artist_id, &plan.target, roots),
        "files_to_move": plan.files.len() - same_hash_skip_count,
        "conflict_count": same_hash_skip_count + renamed_conflict_count,
        "same_hash_skip_count": same_hash_skip_count,
        "renamed_conflict_count": renamed_conflict_count,
        "tags_to_merge": plan.source_tags.len(),
        "tags_to_create": tags_to_create,
        "tags_reused": tags_reused,
        "links_to_merge": links_total,
        "links_new": links_new,
        "will_transfer_cover": will_transfer_cover,
        "sample_conflicts": sample_conflicts,
        "warnings": plan.warnings,
    }))
}

fn apply_artist_merge_db_in_tx(
    conn: &Connection,
    plan: &PreparedArtistMerge,
) -> Result<(usize, usize, usize, bool)> {
    use MergeFileResolution::*;
    let tx = crate::db::begin_immediate_tx(conn)?;
    let (src_id, dst_id) = (plan.source_artist_id, plan.target_artist_id);

    let mut dst_tags: HashMap<String, i64> = HashMap::new();
    for (tid, name) in query_vec(
        &tx,
        "SELECT id, name FROM tags WHERE artist_id = ?1",
        [dst_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )? {
        dst_tags.entry(name.to_lowercase()).or_insert(tid);
    }
    let (mut src_to_dst_tag, mut created_tags) = (HashMap::new(), 0usize);
    for (src_tid, src_name, sort_order) in &plan.source_tags {
        let key = src_name.to_lowercase();
        let target_tid = match dst_tags.get(&key) {
            Some(&id) => id,
            None => {
                tx.execute(
                    "INSERT INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)",
                    params![dst_id, src_name, sort_order],
                )?;
                let id = tx.last_insert_rowid();
                dst_tags.insert(key, id);
                created_tags += 1;
                id
            }
        };
        src_to_dst_tag.insert(*src_tid, target_tid);
    }

    let (mut group_relocations, mut cover_remap) = (Vec::new(), HashMap::new());
    let move_tables: Vec<&str> = ["move_candidates", "move_history"]
        .into_iter()
        .filter(|t| table_exists_bool(&tx, t))
        .collect();
    let copy_mapped_tags = |dst_item: i64, old_tids: &[i64]| -> Result<()> {
        for old_tid in old_tids {
            if let Some(&new_tid) = src_to_dst_tag.get(old_tid) {
                tx.execute(
                    "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                    params![dst_item, new_tid],
                )?;
            }
        }
        Ok(())
    };

    for f in &plan.files {
        let old_tids: Vec<i64> = query_vec(
            &tx,
            "SELECT tag_id FROM item_tags WHERE item_id = ?1",
            [f.item_id],
            |r| r.get(0),
        )?;
        match f.resolution {
            DirectMove | RenameWithSuffix => {
                let folder = derive_folder_name_for_artist(&plan.target.db_path, &f.target_db);
                tx.execute(
                    "UPDATE items SET artist_id = ?1, file_path = ?2, file_name = ?3, folder_name = ?4 WHERE id = ?5",
                    params![dst_id, &f.target_db, &f.new_file_name, folder, f.item_id],
                )?;
                copy_mapped_tags(f.item_id, &old_tids)?;
                for old_tid in &old_tids {
                    if src_to_dst_tag.get(old_tid) != Some(old_tid) {
                        tx.execute(
                            "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                            params![f.item_id, old_tid],
                        )?;
                    }
                }
                for tbl in &move_tables {
                    let _ = tx.execute(
                        &format!("UPDATE {tbl} SET artist_id = ?1 WHERE item_id = ?2"),
                        params![dst_id, f.item_id],
                    );
                }
                cover_remap.insert(f.item_id, f.item_id);
                group_relocations.push((f.source_db.clone(), f.target_db.clone()));
            }
            SkipSameHash => {
                if let Some(target_item) = f.existing_target_item_id {
                    copy_mapped_tags(target_item, &old_tids)?;
                    if check_exists(
                        &tx,
                        "SELECT EXISTS(SELECT 1 FROM item_favorites WHERE item_id = ?1)",
                        [f.item_id],
                    ) {
                        tx.execute(
                            "INSERT OR IGNORE INTO item_favorites (item_id) VALUES (?1)",
                            [target_item],
                        )?;
                    }
                    cover_remap.insert(f.item_id, target_item);
                }
                tx.execute("DELETE FROM items WHERE id = ?1", [f.item_id])?;
            }
        }
    }

    let merged_links = if table_exists_bool(&tx, "artist_profile_links") {
        let changed = tx.execute(
            "INSERT OR IGNORE INTO artist_profile_links (artist_id, kind, platform, url, host, created_at, updated_at)
             SELECT ?1, kind, platform, url, host, created_at, updated_at FROM artist_profile_links WHERE artist_id = ?2",
            params![dst_id, src_id],
        )?;
        tx.execute(
            "DELETE FROM artist_profile_links WHERE artist_id = ?1",
            [src_id],
        )?;
        changed
    } else {
        0
    };

    let mut transferred_cover = false;
    if table_exists_bool(&tx, "artist_covers") {
        if let Some((src_cover, updated_at)) = query_opt::<(i64, String), _, _>(
            &tx,
            "SELECT item_id, updated_at FROM artist_covers WHERE artist_id = ?1",
            [src_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )? {
            let mapped = cover_remap.get(&src_cover).copied().unwrap_or(src_cover);
            if !check_exists(&tx, "SELECT EXISTS(SELECT 1 FROM artist_covers WHERE artist_id = ?1)", [dst_id])
                && check_exists(&tx, "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1 AND artist_id = ?2 AND COALESCE(missing, 0) = 0)", params![mapped, dst_id])
            {
                tx.execute(
                    "INSERT OR IGNORE INTO artist_covers (artist_id, item_id, updated_at) VALUES (?1, ?2, ?3)",
                    params![dst_id, mapped, updated_at],
                )?;
                transferred_cover = true;
            }
            tx.execute("DELETE FROM artist_covers WHERE artist_id = ?1", [src_id])?;
        }
    }

    if table_exists_bool(&tx, "artist_archive_passwords") {
        let _ = tx.execute(
            "INSERT INTO artist_archive_passwords (artist_id, password, hit_count, last_used_at)
             SELECT ?1, password, hit_count, last_used_at FROM artist_archive_passwords WHERE artist_id = ?2
             ON CONFLICT(artist_id, password) DO UPDATE SET
               hit_count = artist_archive_passwords.hit_count + excluded.hit_count,
               last_used_at = MAX(artist_archive_passwords.last_used_at, excluded.last_used_at)",
            params![dst_id, src_id],
        );
        let _ = tx.execute(
            "DELETE FROM artist_archive_passwords WHERE artist_id = ?1",
            [src_id],
        );
    }
    if table_exists_bool(&tx, "folder_rename_plans") {
        let _ = tx.execute(
            "DELETE FROM folder_rename_plans WHERE artist_id = ?1",
            [src_id],
        );
    }
    if !group_relocations.is_empty() {
        relocate_groups_in_tx(
            &tx,
            &plan.source.root.to_string_lossy(),
            &group_relocations,
            "artist_merge",
        )?;
    }
    tx.execute("DELETE FROM tags WHERE artist_id = ?1", [src_id])?;
    tx.commit()?;
    Ok((
        plan.source_tags.len(),
        created_tags,
        merged_links,
        transferred_cover,
    ))
}

pub fn execute_artist_merge(
    conn: &Connection,
    roots: &MediaRoots,
    source_artist_id: i64,
    target_artist_id: i64,
) -> Result<Value> {
    let plan = prepare_artist_merge(conn, roots, source_artist_id, target_artist_id)?;
    let moves: Vec<(PathBuf, PathBuf)> = plan
        .files
        .iter()
        .filter(|f| f.resolution != MergeFileResolution::SkipSameHash)
        .map(|f| (f.source_real.clone(), f.target_real.clone()))
        .collect();
    let (backup, (merged_tags_count, created_tags_count, merged_links_count, transferred_cover)) =
        run_file_moves_with_tx(
            conn,
            roots,
            &plan.target,
            "create online backup before artist merge",
            &moves,
            |c| apply_artist_merge_db_in_tx(c, &plan),
        )?;

    remove_empty_parents_strict(moves.into_iter().map(|(src, _)| src), &plan.source.root);
    let source_dir_removed = try_remove_empty_artist_root(&plan.source.root, roots);

    let remaining_items: i64 = query_scalar(
        conn,
        "SELECT COUNT(*) FROM items WHERE artist_id = ?1",
        params![source_artist_id],
    )?;
    let (mut source_artist_removed, mut source_artist_marked_missing) = (false, false);
    if remaining_items == 0 {
        if source_dir_removed {
            conn.execute(
                "DELETE FROM artists WHERE id = ?1",
                params![source_artist_id],
            )?;
            source_artist_removed = true;
        } else {
            conn.execute(
                "UPDATE artists SET missing = 1, missing_at = ?1 WHERE id = ?2",
                params![now_unix_secs(), source_artist_id],
            )?;
            source_artist_marked_missing = true;
        }
    }
    invalidate_artists_cache();

    let (mut moved_files, mut skipped_duplicates, mut renamed_conflicts_count) =
        (Vec::new(), Vec::new(), 0usize);
    for f in &plan.files {
        if f.resolution == MergeFileResolution::SkipSameHash {
            skipped_duplicates.push(json!({
                "item_id": f.item_id,
                "source_path": f.source_db,
                "existing_target_path": f.target_db,
                "content_hash": f.content_hash,
                "reason": "identical_content_hash",
            }));
        } else {
            if f.resolution == MergeFileResolution::RenameWithSuffix {
                renamed_conflicts_count += 1;
            }
            moved_files.push(json!({
                "item_id": f.item_id,
                "from_path": f.source_db,
                "to_path": f.target_db,
                "file_name": f.new_file_name,
                "resolution": f.resolution.as_str(),
            }));
        }
    }

    Ok(json!({
        "ok": true,
        "backup": backup,
        "source_artist_id": source_artist_id,
        "target_artist_id": target_artist_id,
        "moved_files_count": moved_files.len(),
        "renamed_conflicts_count": renamed_conflicts_count,
        "skipped_duplicates_count": skipped_duplicates.len(),
        "merged_tags_count": merged_tags_count,
        "created_tags_count": created_tags_count,
        "merged_links_count": merged_links_count,
        "transferred_cover": transferred_cover,
        "source_dir_removed": source_dir_removed,
        "source_artist_removed": source_artist_removed,
        "source_artist_marked_missing": source_artist_marked_missing,
        "moved_files": moved_files,
        "skipped_duplicates": skipped_duplicates,
    }))
}

fn try_remove_empty_artist_root(artist_root: &Path, roots: &MediaRoots) -> bool {
    let Ok(artist_canon) = safe_canonicalize(artist_root) else {
        return false;
    };
    let is_media_root = roots
        .real_paths
        .iter()
        .any(|r| safe_canonicalize(r).is_ok_and(|rc| rc == artist_canon));
    !is_media_root
        && path_under_authorized_roots(artist_root, roots)
        && directory_is_empty_or_junk(artist_root)
        && fs::remove_dir(artist_root).is_ok()
}

// ---------------------------------------------------------------------------
// 2B. Cross-Artist Item Move (Preview + Execute + Audit Undo)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CrossArtistConflict {
    item_id: i64,
    file_name: String,
    reason: &'static str,
    target_path: String,
}

struct CrossArtistMoveItemPlan {
    item_id: i64,
    from_artist_id: i64,
    from_artist_root: PathBuf,
    from_db: String,
    from_real: PathBuf,
    from_folder_name: String,
    to_db: String,
    to_real: PathBuf,
    file_name: String,
    tag_names: Vec<String>,
}

struct PreparedCrossArtistMove {
    target_artist_id: i64,
    target: ResolvedArtist,
    target_subfolder: String,
    target_dir_db: String,
    target_folder_name: String,
    items: Vec<CrossArtistMoveItemPlan>,
    conflicts: Vec<CrossArtistConflict>,
    tags_to_reuse: Vec<String>,
    tags_to_create: Vec<String>,
}

fn normalize_optional_subfolder(raw: Option<&str>) -> Result<String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    if trimmed.contains('\0') {
        return Err(bad_req("invalid target_subfolder"));
    }
    validate_relative_folder(trimmed).map_err(|_| bad_req("invalid target_subfolder"))
}

fn prepare_cross_artist_move(
    conn: &Connection,
    roots: &MediaRoots,
    item_ids: &[i64],
    target_artist_id: i64,
    target_subfolder: Option<&str>,
) -> Result<PreparedCrossArtistMove> {
    if item_ids.is_empty() {
        return Err(bad_req("item_ids must not be empty"));
    }
    if item_ids.len() > MAX_CROSS_ARTIST_MOVE_ITEMS {
        return Err(bad_req(format!(
            "cannot move more than {MAX_CROSS_ARTIST_MOVE_ITEMS} items in one batch"
        )));
    }
    if target_artist_id <= 0 {
        return Err(bad_req("invalid target_artist_id"));
    }

    let clean_subfolder = normalize_optional_subfolder(target_subfolder)?;
    let target = resolve_artist_dir(conn, roots, target_artist_id, Some(false), "target artist")?;
    let target_dir_real = if clean_subfolder.is_empty() {
        target.root.clone()
    } else {
        target.root.join(&clean_subfolder)
    };
    if !existing_ancestor_under_dir_canon(&target_dir_real, &target.canon)
        || !path_under_authorized_roots(&target_dir_real, roots)
    {
        return Err(forbidden(
            "target subfolder escapes target artist root or authorized media roots",
        ));
    }
    if target_dir_real.exists() {
        let meta = fs::symlink_metadata(&target_dir_real)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(conflict(
                "target subfolder exists and is not a regular directory",
            ));
        }
    }
    let target_dir_db = db_path_under_artist(&target.db_path, &clean_subfolder);
    let target_folder_name = Path::new(&clean_subfolder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    let target_tags_binary: HashSet<String> = query_vec(
        conn,
        "SELECT name FROM tags WHERE artist_id = ?1",
        [target_artist_id],
        |r| r.get(0),
    )?
    .into_iter()
    .collect();
    let dedup_ids = dedup_positive_ids(item_ids, "item_ids must be positive")?;

    let (mut planned_items, mut conflicts, mut claimed_targets) = (
        Vec::with_capacity(dedup_ids.len()),
        Vec::new(),
        HashSet::new(),
    );
    let (mut reuse_set, mut create_set) = (BTreeSet::new(), BTreeSet::new());
    let mut artist_root_cache: HashMap<i64, (PathBuf, PathBuf)> = HashMap::new();

    for item_id in dedup_ids {
        let (from_artist_id, from_db, file_name, from_folder_name, missing): (i64, String, String, String, i64) = query_opt(
            conn,
            "SELECT artist_id, file_path, file_name, folder_name, COALESCE(missing, 0) FROM items WHERE id = ?1",
            [item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?
        .ok_or_else(|| not_found(format!("item #{item_id} not found")))?;
        if missing != 0 {
            return Err(conflict(format!("item #{item_id} is marked missing")));
        }
        validate_file_name_only(&file_name)?;
        if let Entry::Vacant(e) = artist_root_cache.entry(from_artist_id) {
            let src =
                resolve_artist_dir(conn, roots, from_artist_id, Some(false), "source artist")?;
            e.insert((src.root, src.canon));
        }
        let (from_artist_root, from_artist_canon) = artist_root_cache[&from_artist_id].clone();
        let from_real = roots.map_to_real(&from_db)?;
        verify_regular_source_file(
            &from_real,
            &from_artist_canon,
            roots,
            &format!("source file for item #{item_id}"),
        )?;

        let to_real = target_dir_real.join(&file_name);
        let to_db = db_path_under_artist(&target_dir_db, &file_name);
        let to_real_str = norm_path(&to_real);
        let reason = if from_artist_id == target_artist_id {
            Some("same_artist")
        } else if path_occupied_on_disk(&to_real) {
            Some("target_exists")
        } else if !claimed_targets.insert(to_real_str.to_ascii_lowercase()) {
            Some("duplicate_target_in_batch")
        } else if find_active_item_at_paths(conn, Some(item_id), &to_db, &to_real_str)?.is_some() {
            Some("target_occupied_in_db")
        } else {
            None
        };
        if let Some(reason) = reason {
            conflicts.push(CrossArtistConflict {
                item_id,
                file_name: file_name.clone(),
                reason,
                target_path: to_db.clone(),
            });
        }

        let tag_names = load_item_tag_names(conn, item_id)?;
        for name in &tag_names {
            if target_tags_binary.contains(name) {
                reuse_set.insert(name.clone());
            } else {
                create_set.insert(name.clone());
            }
        }
        planned_items.push(CrossArtistMoveItemPlan {
            item_id,
            from_artist_id,
            from_artist_root,
            from_db: normalize_slashes(&from_db),
            from_real,
            from_folder_name,
            to_db,
            to_real,
            file_name,
            tag_names,
        });
    }

    Ok(PreparedCrossArtistMove {
        target_artist_id,
        target,
        target_subfolder: clean_subfolder,
        target_dir_db,
        target_folder_name,
        items: planned_items,
        conflicts,
        tags_to_reuse: reuse_set.into_iter().collect(),
        tags_to_create: create_set.into_iter().collect(),
    })
}

pub fn preview_cross_artist_move(
    conn: &Connection,
    roots: &MediaRoots,
    item_ids: &[i64],
    target_artist_id: i64,
    target_subfolder: Option<&str>,
) -> Result<Value> {
    let plan =
        prepare_cross_artist_move(conn, roots, item_ids, target_artist_id, target_subfolder)?;
    let items: Vec<Value> = plan
        .items
        .iter()
        .map(|i| {
            json!({
                "item_id": i.item_id, "from_artist_id": i.from_artist_id, "from_path": i.from_db,
                "to_path": i.to_db, "file_name": i.file_name, "tag_names": i.tag_names,
            })
        })
        .collect();
    Ok(json!({
        "ok": true, "can_execute": plan.conflicts.is_empty(),
        "target_artist": artist_ref(plan.target_artist_id, &plan.target, roots),
        "target_subfolder": plan.target_subfolder, "item_count": plan.items.len(),
        "conflict_count": plan.conflicts.len(), "conflicts": plan.conflicts,
        "tags_to_reuse": plan.tags_to_reuse, "tags_to_create": plan.tags_to_create, "items": items,
    }))
}

pub fn execute_cross_artist_move(
    conn: &Connection,
    roots: &MediaRoots,
    item_ids: &[i64],
    target_artist_id: i64,
    target_subfolder: Option<&str>,
) -> Result<Value> {
    ensure_organize_extra_tables(conn)?;
    let plan =
        prepare_cross_artist_move(conn, roots, item_ids, target_artist_id, target_subfolder)?;
    if let Some(first) = plan.conflicts.first() {
        return Err(conflict(format!(
            "cannot move items due to {} conflict(s): {}",
            plan.conflicts.len(),
            first.reason
        )));
    }

    let batch_id = uuid::Uuid::new_v4().to_string();
    let audit_moved: Vec<AuditMovedFile> = plan
        .items
        .iter()
        .map(|i| AuditMovedFile {
            item_id: i.item_id,
            from_path: i.from_db.clone(),
            to_path: i.to_db.clone(),
            from_artist_id: Some(i.from_artist_id),
            to_artist_id: Some(plan.target_artist_id),
            from_folder_name: Some(i.from_folder_name.clone()),
            from_tag_names: Some(i.tag_names.clone()),
        })
        .collect();
    let source_summary = plan
        .items
        .first()
        .and_then(|i| Path::new(&i.from_db).parent())
        .map(norm_path)
        .unwrap_or_default();
    let audit_artist_id = plan
        .items
        .first()
        .map(|i| i.from_artist_id)
        .unwrap_or(plan.target_artist_id);
    let moves: Vec<(PathBuf, PathBuf)> = plan
        .items
        .iter()
        .map(|i| (i.from_real.clone(), i.to_real.clone()))
        .collect();

    let (backup, ()) = run_file_moves_with_tx(
        conn,
        roots,
        &plan.target,
        "create online backup before cross-artist move",
        &moves,
        |c| {
            let tx = crate::db::begin_immediate_tx(c)?;
            for item in &plan.items {
                if tx.execute(
                    "UPDATE items SET artist_id = ?1, file_path = ?2, folder_name = ?3
                     WHERE id = ?4 AND artist_id = ?5 AND COALESCE(missing, 0) = 0",
                    params![
                        plan.target_artist_id,
                        &item.to_db,
                        &plan.target_folder_name,
                        item.item_id,
                        item.from_artist_id
                    ],
                )? != 1
                {
                    bail!("stale_state: item #{} changed concurrently", item.item_id);
                }
                remap_item_tags_binary_in_tx(
                    &tx,
                    item.item_id,
                    item.from_artist_id,
                    plan.target_artist_id,
                    &item.tag_names,
                )?;
            }
            relocate_groups_by_root(
                &tx,
                plan.items.iter().map(|i| {
                    (
                        i.from_artist_root.as_path(),
                        i.from_db.clone(),
                        i.to_db.clone(),
                    )
                }),
                AUDIT_MODE_CROSS_ARTIST_MOVE,
            )?;
            record_archive_audit_in_tx(
                &tx,
                &batch_id,
                audit_artist_id,
                AUDIT_MODE_CROSS_ARTIST_MOVE,
                &source_summary,
                &plan.target_dir_db,
                &audit_moved,
            )?;
            tx.commit()?;
            Ok(())
        },
    )?;

    cleanup_empty_parents_by_root(
        plan.items
            .iter()
            .map(|i| (i.from_artist_root.clone(), i.from_real.clone())),
    );
    invalidate_artists_cache();
    Ok(json!({
        "ok": true, "batch_id": batch_id, "backup": backup, "moved_count": audit_moved.len(),
        "target_artist_id": plan.target_artist_id, "target_subfolder": plan.target_subfolder, "moved_files": audit_moved,
    }))
}

// ---------------------------------------------------------------------------
// 3. Background Cold-Storage .7z Queue
// ---------------------------------------------------------------------------

pub fn is_cold_storage_source_file(path: &Path) -> bool {
    is_compressible_raw_source_file(path)
        || path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("kra"))
}

fn sanitize_optional_archive_name(raw: Option<&str>) -> Result<String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    if trimmed.len() > 180
        || trimmed.contains(['/', '\\', '\0'])
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return Err(bad_req("invalid archive_name"));
    }
    Ok(if trimmed.to_ascii_lowercase().ends_with(".7z") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.7z")
    })
}

pub fn enqueue_cold_storage_job(
    conn: &Connection,
    roots: &MediaRoots,
    item_ids: &[i64],
    artist_id: Option<i64>,
    archive_name: Option<&str>,
) -> Result<EnqueuedColdStorageJob> {
    if item_ids.is_empty() && artist_id.is_none() {
        return Err(bad_req("item_ids or artist_id is required"));
    }
    if item_ids.len() > MAX_COLD_STORAGE_ASYNC_ITEMS {
        return Err(bad_req(format!(
            "单次最多压缩 {MAX_COLD_STORAGE_ASYNC_ITEMS} 个源文件"
        )));
    }
    let clean_archive_name = sanitize_optional_archive_name(archive_name)?;

    let map_item = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
    let raw_rows: Vec<(i64, String, Option<i64>)> = if !item_ids.is_empty() {
        let mut out = Vec::with_capacity(item_ids.len());
        for id in dedup_positive_ids(item_ids, "invalid item_id")? {
            let row = query_opt(
                conn,
                "SELECT id, file_path, artist_id FROM items WHERE id = ?1 AND COALESCE(missing, 0) = 0",
                [id],
                map_item,
            )?
            .ok_or_else(|| not_found(format!("item #{id} not found")))?;
            out.push(row);
        }
        out
    } else {
        let aid = artist_id.expect("checked is_some above");
        let _ = load_artist(conn, aid)?;
        query_vec(
            conn,
            "SELECT id, file_path, artist_id FROM items
             WHERE artist_id = ?1 AND media_type = 'source' AND COALESCE(missing, 0) = 0
             ORDER BY id ASC LIMIT ?2",
            params![aid, MAX_COLD_STORAGE_ASYNC_ITEMS as i64],
            map_item,
        )?
    };

    let explicit_items = !item_ids.is_empty();
    let (mut targets, mut resolved_ids, mut resolved_artist_id) =
        (Vec::new(), Vec::new(), artist_id);
    for (id, raw_path, row_artist_id) in raw_rows {
        let full_path = resolve_allowed_path(&raw_path, roots).map_err(|_| {
            forbidden(format!(
                "item #{id} path is outside authorized media roots or missing"
            ))
        })?;
        if !full_path.is_file() {
            return Err(not_found(format!(
                "source file missing on disk for item #{id}"
            )));
        }
        if !is_cold_storage_source_file(&full_path) {
            if explicit_items {
                return Err(bad_req("仅支持压缩 .psd / .psb / .clip / .kra 源文件"));
            }
            continue;
        }
        resolved_artist_id = resolved_artist_id.or(row_artist_id);
        resolved_ids.push(id);
        targets.push(EnqueuedColdStorageTarget {
            item_id: id,
            full_path,
            artist_id: row_artist_id,
        });
    }
    if targets.is_empty() {
        return Err(bad_req("没有可压缩的 .psd / .psb / .clip / .kra 源文件"));
    }

    ensure_organize_extra_tables(conn)?;
    let now = utc_now_iso();
    let total_files = targets.len() as i64;
    conn.execute(
        "INSERT INTO cold_storage_jobs
         (artist_id, item_ids_json, archive_name, target_archive_path, status,
          total_files, processed_files, bytes_saved, error_message, created_at, updated_at)
         VALUES (?1, ?2, ?3, '', 'queued', ?4, 0, 0, NULL, ?5, ?5)",
        params![
            resolved_artist_id,
            serde_json::to_string(&resolved_ids)?,
            &clean_archive_name,
            total_files,
            &now
        ],
    )?;
    let job = ColdStorageJobRecord {
        id: conn.last_insert_rowid(),
        artist_id: resolved_artist_id,
        item_ids: resolved_ids,
        archive_name: clean_archive_name,
        target_archive_path: String::new(),
        status: "queued".to_string(),
        total_files,
        processed_files: 0,
        bytes_saved: 0,
        error_message: None,
        created_at: now.clone(),
        updated_at: now,
    };
    Ok(EnqueuedColdStorageJob { job, targets })
}

#[derive(Default)]
struct ColdStorageProgress {
    job_id: i64,
    total: u64,
    processed: i64,
    bytes_saved: i64,
    archive_name: String,
    archive_path: String,
}

impl ColdStorageProgress {
    fn publish(&self, bus: &EventBus, status: &str, error: Option<&str>) {
        let processed = self.processed.max(0) as u64;
        let progress = if self.total == 0 {
            0.0
        } else {
            (processed as f64 / self.total as f64).clamp(0.0, 1.0)
        };
        bus.publish_task(json!({
            "id": format!("cold-storage-{}", self.job_id), "kind": "cold_storage", "job_id": self.job_id,
            "title": "冷存储压缩", "status": status, "current": processed, "total": self.total,
            "progress": progress, "bytes_saved": self.bytes_saved, "archive_name": self.archive_name,
            "detail": error.unwrap_or(status), "tab": "maintenance",
        }));
    }

    fn report(
        &self,
        pool: &Arc<DbPool>,
        bus: &EventBus,
        status: &str,
        update_paths: bool,
        error: Option<&str>,
    ) {
        if let Ok(conn) = pool.get() {
            let (name, path) = if update_paths {
                (
                    Some(self.archive_name.as_str()),
                    Some(self.archive_path.as_str()),
                )
            } else {
                (None, None)
            };
            let _ = conn.execute(
                "UPDATE cold_storage_jobs
                 SET status = ?1, processed_files = ?2, bytes_saved = ?3,
                     archive_name = COALESCE(?4, archive_name),
                     target_archive_path = COALESCE(?5, target_archive_path),
                     error_message = ?6, updated_at = ?7
                 WHERE id = ?8",
                params![
                    status,
                    self.processed,
                    self.bytes_saved,
                    name,
                    path,
                    error,
                    utc_now_iso(),
                    self.job_id
                ],
            );
        }
        self.publish(bus, status, error);
    }
}

pub fn spawn_cold_storage_job(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    scan: Arc<ScanControl>,
    event_bus: EventBus,
    enqueued: EnqueuedColdStorageJob,
) -> tokio::task::JoinHandle<()> {
    let (job_id, total) = (enqueued.job.id, enqueued.job.total_files.max(0) as u64);
    ColdStorageProgress {
        job_id,
        total,
        archive_name: enqueued.job.archive_name.clone(),
        ..Default::default()
    }
    .publish(&event_bus, "queued", None);
    tokio::spawn(async move {
        let bus_clone = event_bus.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            run_cold_storage_job_blocking(&pool, &roots, &scan, &bus_clone, enqueued)
        })
        .await
        {
            log_error!("cold storage background job #{job_id} panicked: {err}");
            ColdStorageProgress {
                job_id,
                total,
                ..Default::default()
            }
            .publish(&event_bus, "failed", Some("internal worker error"));
        }
    })
}

pub fn run_cold_storage_job_blocking(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    scan: &Arc<ScanControl>,
    event_bus: &EventBus,
    enqueued: EnqueuedColdStorageJob,
) {
    let job_id = enqueued.job.id;
    let custom_name = enqueued.job.archive_name.trim().to_string();
    let mut progress = ColdStorageProgress {
        job_id,
        total: enqueued.targets.len() as u64,
        archive_name: custom_name.clone(),
        ..Default::default()
    };
    progress.report(pool, event_bus, "running", false, None);

    let (mut errors, mut touched_artists) = (Vec::new(), BTreeSet::new());
    let mut record_packed =
        |packed: ColdStoragePackedArchive, path: &Path, items: &[EnqueuedColdStorageTarget]| {
            progress.bytes_saved = progress.bytes_saved.saturating_add(packed.saved_bytes);
            progress.archive_name = packed.archive_name;
            progress.archive_path = norm_path(path);
            for target in items {
                if let Ok(conn) = pool.get() {
                    let _ = recycle_compressed_source_file(&conn, roots, &target.full_path);
                }
                if let Some(aid) = target.artist_id {
                    touched_artists.insert(aid);
                }
                progress.processed += 1;
                progress.report(pool, event_bus, "running", true, None);
            }
        };

    if !custom_name.is_empty() && enqueued.targets.len() > 1 {
        let paths: Vec<PathBuf> = enqueued
            .targets
            .iter()
            .map(|t| t.full_path.clone())
            .collect();
        match compress_bundle_to_named_7z(roots, &paths, &custom_name) {
            Ok((packed, target_path)) => record_packed(packed, &target_path, &enqueued.targets),
            Err(err) => {
                log_error!("cold storage bundle job #{job_id} failed: {err:#}");
                errors.push(err.to_string());
            }
        }
    } else {
        let override_name = (!custom_name.is_empty()).then_some(custom_name.as_str());
        for target in &enqueued.targets {
            match compress_any_source_file_to_7z(roots, &target.full_path, override_name) {
                Ok((packed, path)) => record_packed(packed, &path, std::slice::from_ref(target)),
                Err(err) => {
                    log_error!(
                        "cold storage job #{job_id} failed on item #{}: {err:#}",
                        target.item_id
                    );
                    errors.push(format!("item #{}: {err}", target.item_id));
                }
            }
        }
    }

    if !touched_artists.is_empty() {
        if let (Some(_guard), Ok(conn)) = (scan.try_claim(), pool.get()) {
            for aid in touched_artists {
                let _ = run_scan_claimed(&conn, roots, scan, Some(aid), None);
            }
        }
    }
    let err_summary = (!errors.is_empty()).then(|| errors.join("; "));
    progress.report(
        pool,
        event_bus,
        if err_summary.is_none() {
            "completed"
        } else {
            "failed"
        },
        true,
        err_summary.as_deref(),
    );
}

fn validate_cold_storage_source(path: &Path, roots: &MediaRoots) -> Result<()> {
    if !path_under_authorized_roots(path, roots) {
        bail!("source path is outside authorized media roots");
    }
    if !path.is_file() {
        bail!("源文件不存在");
    }
    if !is_cold_storage_source_file(path) {
        bail!("仅支持压缩 .psd / .psb / .clip / .kra 源文件");
    }
    Ok(())
}

fn compress_any_source_file_to_7z(
    roots: &MediaRoots,
    source_path: &Path,
    custom_archive_name: Option<&str>,
) -> Result<(ColdStoragePackedArchive, PathBuf)> {
    validate_cold_storage_source(source_path, roots)?;
    let parent_dir = source_path
        .parent()
        .ok_or_else(|| anyhow!("invalid source parent directory"))?;
    if custom_archive_name.is_none() && is_compressible_raw_source_file(source_path) {
        let packed = compress_source_file_to_7z(roots, source_path)?;
        let archive_path = parent_dir.join(&packed.archive_name);
        return Ok((packed, archive_path));
    }
    let archive_name = custom_archive_name
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let stem = source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("source");
            format!("{stem}.7z")
        });
    compress_bundle_to_named_7z(roots, &[source_path.to_path_buf()], &archive_name)
}

fn compress_bundle_to_named_7z(
    roots: &MediaRoots,
    sources: &[PathBuf],
    requested_archive_name: &str,
) -> Result<(ColdStoragePackedArchive, PathBuf)> {
    if sources.is_empty() {
        bail!("no source files to compress");
    }
    let mut original_size = 0u64;
    for src in sources {
        validate_cold_storage_source(src, roots)?;
        original_size = original_size.saturating_add(fs::metadata(src)?.len());
    }
    let parent_dir = sources[0]
        .parent()
        .ok_or_else(|| anyhow!("invalid source parent directory"))?;
    if !path_under_authorized_roots(parent_dir, roots) {
        bail!("target directory is outside authorized media roots");
    }

    let stem = Path::new(requested_archive_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("cold_storage");
    let mut final_7z = parent_dir.join(format!("{stem}.7z"));
    for idx in 1usize.. {
        if !final_7z.exists() {
            break;
        }
        final_7z = parent_dir.join(if idx == 1 {
            format!("{stem}_source.7z")
        } else {
            format!("{stem}_source_{idx}.7z")
        });
    }

    let bin = find_7z_binary()?;
    let temp_7z = parent_dir.join(format!(".compressing_{}.7z", uuid::Uuid::new_v4().simple()));
    let _ = fs::remove_file(&temp_7z);
    let run_step = |flags: &[&str],
                    extra: &[PathBuf],
                    timeout: Duration,
                    label: &str,
                    err_prefix: &str|
     -> Result<()> {
        let mut cmd = Command::new(&bin);
        cmd.args(flags).arg(&temp_7z).args(extra);
        let out = run_7z_with_timeout(&mut cmd, timeout, label).inspect_err(|_| {
            let _ = fs::remove_file(&temp_7z);
        })?;
        if !out.status.success() {
            let _ = fs::remove_file(&temp_7z);
            bail!("{err_prefix}: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(())
    };
    run_step(
        &[
            "a",
            "-t7z",
            "-mx=5",
            "-m0=lzma2",
            "-y",
            "-bsp0",
            "-bd",
            "--",
        ],
        sources,
        SEVENZ_ASYNC_COMPRESS_TIMEOUT,
        "7z compress",
        "7z 压缩失败",
    )?;
    run_step(
        &["t", "-y", "-bsp0", "-bd", "--"],
        &[],
        SEVENZ_ASYNC_VERIFY_TIMEOUT,
        "7z verify",
        "7z 完整性校验未通过",
    )?;
    let compressed_size = fs::metadata(&temp_7z).map(|m| m.len()).unwrap_or(0);
    if compressed_size == 0 {
        let _ = fs::remove_file(&temp_7z);
        bail!("7z 完整性校验未通过: empty archive");
    }
    if let Err(err) = fs::rename(&temp_7z, &final_7z) {
        let _ = fs::remove_file(&temp_7z);
        return Err(err).context("publish compressed .7z archive");
    }

    let fname = |p: &Path| {
        p.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    Ok((
        ColdStoragePackedArchive {
            source_name: fname(&sources[0]),
            archive_name: fname(&final_7z),
            original_size,
            compressed_size,
            saved_bytes: (original_size as i64).saturating_sub(compressed_size as i64),
        },
        final_7z,
    ))
}

fn run_7z_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output> {
    fn drain<R: Read + Send + 'static>(
        mut pipe: R,
        limit: u64,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.by_ref().take(limit).read_to_end(&mut buf);
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            buf
        })
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {label}"))?;
    let (Some(out_p), Some(err_p)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = (child.kill(), child.wait());
        bail!("missing child stdio pipe for {label}");
    };
    let (out_t, err_t) = (drain(out_p, 4 * 1024 * 1024), drain(err_p, 2 * 1024 * 1024));
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(std::process::Output {
                status,
                stdout: out_t.join().unwrap_or_default(),
                stderr: err_t.join().unwrap_or_default(),
            });
        }
        if std::time::Instant::now() >= deadline {
            let _ = (child.kill(), child.wait(), out_t.join(), err_t.join());
            bail!("{label} timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn list_cold_storage_jobs(conn: &Connection, limit: usize) -> Result<Value> {
    if !table_exists_bool(conn, "cold_storage_jobs") {
        return Ok(json!({"ok": true, "jobs": [], "total": 0}));
    }
    let jobs: Vec<ColdStorageJobRecord> = query_vec(
        conn,
        "SELECT id, artist_id, item_ids_json, archive_name, target_archive_path,
                status, total_files, processed_files, bytes_saved, error_message,
                created_at, updated_at
         FROM cold_storage_jobs ORDER BY id DESC LIMIT ?1",
        params![limit.clamp(1, MAX_AUDIT_LIST_LIMIT) as i64],
        |row| {
            let ids_raw: String = row.get(2)?;
            Ok(ColdStorageJobRecord {
                id: row.get(0)?,
                artist_id: row.get(1)?,
                item_ids: serde_json::from_str(&ids_raw).unwrap_or_default(),
                archive_name: row.get(3)?,
                target_archive_path: row.get(4)?,
                status: row.get(5)?,
                total_files: row.get(6)?,
                processed_files: row.get(7)?,
                bytes_saved: row.get(8)?,
                error_message: row.get(9)?,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        },
    )?;
    let total: i64 = query_scalar(conn, "SELECT COUNT(*) FROM cold_storage_jobs", [])?;
    Ok(json!({"ok": true, "jobs": jobs, "total": total}))
}

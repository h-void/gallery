use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::{now_unix_i64, now_unix_secs, query_opt, query_vec, table_has_column, utc_now_iso};
#[cfg(target_os = "linux")]
use crate::folder_archive::{
    create_authorized_directory_no_follow, open_authorized_directory_no_follow, open_dir_at,
};
use crate::folder_archive::{
    create_db_backup,
    rename_directory_under_authorized_roots_no_overwrite_expected as rename_dir_nr,
};
use crate::fs_util::{atomic_write_bytes, file_identity, safe_canonicalize};
use crate::media_roots::{normalize_slashes, path_under_authorized_roots, MediaRoots};

fn data_dir() -> PathBuf {
    std::env::var("DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"))
}

fn staging_sibling(path: &Path, prefix: &str) -> PathBuf {
    path.with_file_name(format!("{prefix}{}", uuid::Uuid::new_v4().simple()))
}

fn validate_relative_path(raw: &str, allow_empty: bool, label: &str) -> Result<String> {
    let val = raw.replace('\\', "/").trim().to_string();
    if (!allow_empty && val.is_empty()) || val.starts_with('/') || val.contains(':') {
        bail!("{label} must be relative");
    }
    let val = val.trim_matches('/');
    if val.is_empty() {
        return if allow_empty {
            Ok(String::new())
        } else {
            bail!("{label} contains an invalid segment")
        };
    }
    if val
        .split('/')
        .any(|p| p.is_empty() || matches!(p, "." | ".."))
    {
        bail!("{label} contains an invalid segment");
    }
    Ok(val.to_string())
}

fn resolve_media_root(roots: &MediaRoots, idx: usize) -> Result<&str> {
    let root = roots
        .real_root_at(idx)
        .ok_or_else(|| anyhow!("media root not found"))?;
    if !Path::new(root).is_dir() {
        bail!("media root directory is missing");
    }
    Ok(root)
}

pub fn list_media_root_directories(
    roots: &MediaRoots,
    root_index: usize,
    relative_path: &str,
) -> Result<Value> {
    let root = safe_canonicalize(resolve_media_root(roots, root_index)?)?;
    let rel = validate_relative_path(relative_path, true, "directory path")?;
    let current = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let meta = fs::symlink_metadata(&current)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        bail!("directory not found");
    }
    if !safe_canonicalize(&current)?.starts_with(&root) {
        bail!("directory escapes the configured media root");
    }
    let mut directories: Vec<String> = fs::read_dir(&current)?
        .flatten()
        .filter_map(|e| {
            let m = fs::symlink_metadata(e.path()).ok()?;
            let name = e.file_name().into_string().ok()?;
            (m.is_dir() && !m.file_type().is_symlink() && !name.starts_with('.')).then_some(name)
        })
        .collect();
    directories.sort_by_key(|n| n.to_lowercase());
    Ok(json!({"root_index": root_index, "path": rel, "directories": directories}))
}

pub(crate) fn path_text(path: &Path) -> String {
    normalize_slashes(&path.to_string_lossy())
}

fn path_is_under_root(path: &str, root: &str) -> bool {
    let (p, r_norm) = (normalize_slashes(path), normalize_slashes(root));
    let r = r_norm.trim_end_matches('/');
    !r.is_empty() && (p == r || p.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')))
}

pub(crate) fn remap_path(path: &str, source: &str, target: &str) -> Option<String> {
    let (p, s_norm) = (normalize_slashes(path), normalize_slashes(source));
    let s = s_norm.trim_end_matches('/');
    if p == s {
        return Some(target.to_string());
    }
    p.strip_prefix(s)
        .and_then(|r| r.strip_prefix('/'))
        .map(|suf| format!("{target}/{suf}"))
}

fn remap_any(path: &str, prefixes: &[(&str, &str)]) -> Option<String> {
    prefixes.iter().find_map(|(s, t)| remap_path(path, s, t))
}

fn root_for_source(source: &Path, roots: &MediaRoots) -> Option<usize> {
    let src_canon = safe_canonicalize(source).ok()?;
    roots
        .real_paths
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            safe_canonicalize(r)
                .ok()
                .filter(|c| src_canon.starts_with(c))
                .map(|c| (i, c))
        })
        .max_by_key(|(_, c)| c.components().count())
        .map(|(i, _)| i)
}

fn target_parent_stays_under_root(target: &Path, root: &Path) -> bool {
    let Ok(root) = safe_canonicalize(root) else {
        return false;
    };
    let mut cur = Some(target);
    while let Some(p) = cur {
        if p.exists() {
            return safe_canonicalize(p).is_ok_and(|c| c.starts_with(&root));
        }
        cur = p.parent();
    }
    false
}

fn indexed_conflicts(conn: &Connection, target: &str, artist_id: i64) -> Result<Vec<Value>> {
    // Byte-exact BINARY matching avoids case-folding false positives and LIKE wildcard pitfalls.
    let mut out = Vec::new();
    if let Some(c) = query_opt(
        conn,
        "SELECT id, path FROM artists WHERE id != ? AND path COLLATE BINARY = ? LIMIT 1",
        params![artist_id, target],
        |r| Ok(json!({"artist_id": r.get::<_, i64>(0)?, "path": r.get::<_, String>(1)?})),
    )? {
        out.push(c);
    }
    out.extend(query_vec(
        conn,
        "SELECT id, artist_id, file_path FROM items WHERE artist_id != ?
         AND (file_path COLLATE BINARY = ? OR substr(file_path, 1, length(?) + 1) = ? || '/') LIMIT 20",
        params![artist_id, target, target, target],
        |r| Ok(json!({"item_id": r.get::<_, i64>(0)?, "artist_id": r.get::<_, i64>(1)?, "path": r.get::<_, String>(2)?})),
    )?);
    Ok(out)
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = safe_canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        if let Ok(mut canon) = safe_canonicalize(parent) {
            tail.into_iter().rev().for_each(|seg| canon.push(seg));
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

#[derive(Serialize)]
struct ArtistMovePreview {
    ok: bool,
    artist_id: i64,
    artist_name: String,
    source: String,
    source_identity: Option<(u64, u64)>,
    source_root_index: Option<usize>,
    target_root_index: usize,
    target_root: String,
    destination: String,
    target: String,
    target_exists: bool,
    item_count: i64,
    total_size: i64,
    conflicts: Vec<Value>,
    can_execute: bool,
}

fn build_move_preview(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    root_index: usize,
    destination: &str,
) -> Result<ArtistMovePreview> {
    let (name, source_db): (String, String) = query_opt(
        conn,
        "SELECT name, path FROM artists WHERE id=?",
        [artist_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .ok_or_else(|| anyhow!("artist not found"))?;
    let source = roots.map_to_real(&source_db)?;
    if !source.is_dir() || fs::symlink_metadata(&source)?.file_type().is_symlink() {
        bail!("artist source directory is missing");
    }
    if !path_under_authorized_roots(&source, roots) {
        bail!("artist source is outside configured media roots");
    }
    let rel = validate_relative_path(destination, false, "destination folder")?;
    let root = resolve_media_root(roots, root_index)?;
    let root_path = Path::new(root);
    let target = root_path.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !target_parent_stays_under_root(&target, root_path) {
        bail!("destination escapes the configured media root");
    }
    let src_canon = safe_canonicalize(&source)?;
    let dst_canon = canonicalize_with_existing_ancestor(&target);
    if dst_canon == src_canon || dst_canon.starts_with(&src_canon) {
        bail!("destination cannot be the source or inside it");
    }
    let target_text = path_text(&target);
    let conflicts = indexed_conflicts(conn, &target_text, artist_id)?;
    let (item_count, total_size): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(file_size), 0) FROM items WHERE artist_id=? AND missing=0",
        [artist_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let target_exists = target.exists();
    Ok(ArtistMovePreview {
        ok: true,
        artist_id,
        artist_name: name,
        source: path_text(&source),
        source_identity: dir_identity(&source),
        source_root_index: root_for_source(&source, roots),
        target_root_index: root_index,
        target_root: root.to_string(),
        destination: rel,
        target: target_text,
        target_exists,
        item_count,
        total_size,
        can_execute: !target_exists && conflicts.is_empty(),
        conflicts,
    })
}

pub fn preview_artist_folder_move(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    root_index: usize,
    destination: &str,
) -> Result<Value> {
    Ok(serde_json::to_value(build_move_preview(
        conn,
        roots,
        artist_id,
        root_index,
        destination,
    )?)?)
}

#[cfg(any(not(target_os = "linux"), test))]
fn copy_dir_recursive(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), target.join(entry.file_name()));
        let meta = fs::symlink_metadata(&src)?;
        if meta.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else if meta.is_file() {
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dst)
                .with_context(|| format!("create {}", dst.display()))?;
            let mut inp =
                fs::File::open(&src).with_context(|| format!("open {}", src.display()))?;
            std::io::copy(&mut inp, &mut out).with_context(|| format!("copy {}", src.display()))?;
        } else {
            bail!("unsupported filesystem entry {}", src.display());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn openat_file(
    parent: std::os::raw::c_int,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> std::io::Result<fs::File> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, mode) };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "linux")]
fn copy_directory_contents_no_follow(
    src_fd: std::os::raw::c_int,
    dst_fd: std::os::raw::c_int,
) -> Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    const ENOTDIR: i32 = 20;
    for entry in fs::read_dir(PathBuf::from("/proc/self/fd").join(src_fd.to_string()))? {
        let name = entry?.file_name();
        let printable = name.to_string_lossy().to_string();
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| anyhow!("directory entry contains a NUL byte"))?;
        match open_dir_at(src_fd, &c_name) {
            Ok(src_child) => {
                if unsafe { libc::mkdirat(dst_fd, c_name.as_ptr(), 0o755) } != 0 {
                    return Err(std::io::Error::last_os_error())
                        .with_context(|| format!("create staging directory {printable}"));
                }
                let dst_child = open_dir_at(dst_fd, &c_name)
                    .with_context(|| format!("create staging directory {printable}"))?;
                copy_directory_contents_no_follow(src_child.as_raw_fd(), dst_child.as_raw_fd())?;
            }
            Err(err) if err.raw_os_error() == Some(ENOTDIR) => {
                let mut src = openat_file(
                    src_fd,
                    &c_name,
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                    0,
                )
                .with_context(|| format!("copy staging file {printable}"))?;
                if !src.metadata()?.is_file() {
                    bail!("source entry is not a regular file");
                }
                let mut dst = openat_file(
                    dst_fd,
                    &c_name,
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_CLOEXEC
                        | libc::O_NOFOLLOW,
                    0o644,
                )
                .with_context(|| format!("copy staging file {printable}"))?;
                std::io::copy(&mut src, &mut dst)
                    .with_context(|| format!("copy staging file {printable}"))?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn copy_artist_tree_to_staging(source: &Path, staging: &Path, roots: &MediaRoots) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let src = open_authorized_directory_no_follow(source, roots)?;
        let dst = create_authorized_directory_no_follow(staging, roots)?;
        copy_directory_contents_no_follow(src.as_raw_fd(), dst.as_raw_fd())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = roots;
        copy_dir_recursive(source, staging)
    }
}

fn remap_column_in_tx(
    conn: &Connection,
    table: &str,
    column: &str,
    artist_id: Option<i64>,
    prefixes: &[(&str, &str)],
    touch_updated_at: bool,
) -> Result<i64> {
    if prefixes.is_empty()
        || !table_has_column(conn, table, column)?
        || (artist_id.is_some() && !table_has_column(conn, table, "artist_id")?)
    {
        return Ok(0);
    }
    let (where_sql, bind): (&str, Vec<i64>) = match artist_id {
        Some(aid) => (" WHERE artist_id=?", vec![aid]),
        None => ("", Vec::new()),
    };
    let rows: Vec<(i64, String)> = query_vec(
        conn,
        &format!("SELECT id, {column} FROM {table}{where_sql}"),
        rusqlite::params_from_iter(bind),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut changed = 0;
    for (id, path) in rows {
        if let Some(next) = remap_any(&path, prefixes) {
            if touch_updated_at {
                conn.execute(
                    &format!("UPDATE {table} SET {column}=?1, updated_at=?2 WHERE id=?3"),
                    params![next, utc_now_iso(), id],
                )?;
            } else {
                conn.execute(
                    &format!("UPDATE {table} SET {column}=?1 WHERE id=?2"),
                    params![next, id],
                )?;
            }
            changed += 1;
        }
    }
    Ok(changed)
}

/// Rewrite active recycle entries (`original_path` and snapshot `file_path` together) for a move.
pub(crate) fn update_recycle_entries_for_move(
    conn: &Connection,
    artist_id: i64,
    source: &str,
    target: &str,
) -> Result<i64> {
    update_recycle_entries_for_move_multi(conn, artist_id, &[(source, target)])
}

fn update_recycle_entries_for_move_multi(
    conn: &Connection,
    artist_id: i64,
    prefixes: &[(&str, &str)],
) -> Result<i64> {
    if !table_has_column(conn, "recycle_entries", "original_path")?
        || !table_has_column(conn, "recycle_entries", "item_snapshot")?
    {
        return Ok(0);
    }
    let rows = query_vec(
        conn,
        "SELECT id, original_path, item_snapshot FROM recycle_entries WHERE artist_id=? AND status IN ('recycled','moving')",
        [artist_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    )?;
    let mut changed = 0;
    for (id, orig, snap_raw) in rows {
        let Some(new_orig) = remap_any(&orig, prefixes) else {
            continue;
        };
        let encoded = (|| -> Result<String> {
            let mut snap: Value =
                serde_json::from_str(&snap_raw).map_err(|e| anyhow!("parse item_snapshot: {e}"))?;
            let fp = snap
                .as_object()
                .ok_or_else(|| anyhow!("item_snapshot is not an object"))?
                .get("file_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("item_snapshot has no file_path"))?;
            snap["file_path"] =
                Value::String(remap_any(fp, prefixes).ok_or_else(|| {
                    anyhow!("snapshot file_path does not remap under source prefix")
                })?);
            serde_json::to_string(&snap).map_err(|e| anyhow!("encode item_snapshot: {e}"))
        })();
        match encoded {
            Ok(enc) => {
                conn.execute(
                    "UPDATE recycle_entries SET original_path=?, item_snapshot=? WHERE id=?",
                    params![new_orig, enc, id],
                )?;
                changed += 1;
            }
            Err(err) => log_error!("artist move: recycle entry {id} left unremapped: {err}"),
        }
    }
    Ok(changed)
}

#[derive(Debug)]
struct ArtistMoveOutcome {
    renamed: bool,
    staged_source: Option<PathBuf>,
    staged_source_identity: Option<(u64, u64)>,
    published_identity: Option<(u64, u64)>,
}

fn dir_identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_dir())
        .and_then(|m| file_identity(&m))
}

fn remove_owned_dir(path: &Path, expected: Option<(u64, u64)>) -> std::io::Result<()> {
    if (expected.is_some() && dir_identity(path) != expected)
        || !fs::symlink_metadata(path)?.is_dir()
    {
        return Err(std::io::Error::other(
            "operation-owned directory identity changed before cleanup",
        ));
    }
    fs::remove_dir_all(path)
}

fn copy_fallback_allowed(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(18) | Some(17)) // EXDEV / ERROR_NOT_SAME_DEVICE
}

fn record_retained_directory(retained: &Path, source: &Path, target: &Path, reason: &str) {
    let dir = data_dir().join("retained-dirs");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let rec = json!({
        "retained_path": retained.to_string_lossy(),
        "source": source.to_string_lossy(),
        "target": target.to_string_lossy(),
        "reason": reason,
        "recorded_at": now_unix_secs(),
    });
    let _ = fs::write(
        dir.join(format!("{}.json", uuid::Uuid::new_v4().simple())),
        rec.to_string(),
    );
}

fn prune_retained_directory_records() -> usize {
    let Ok(entries) = fs::read_dir(data_dir().join("retained-dirs")) else {
        return 0;
    };
    let mut live = 0;
    for path in entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
    {
        let kept = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|r| r.get("retained_path")?.as_str().map(str::to_owned))
            .is_some_and(|p| Path::new(&p).exists());
        if kept {
            live += 1;
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    live
}

/// Move the artist tree via no-replace rename, or copy-to-staging + no-replace publish on EXDEV.
fn move_artist_tree(
    source: &Path,
    target: &Path,
    roots: &MediaRoots,
    expected_source_identity: Option<(u64, u64)>,
) -> Result<ArtistMoveOutcome> {
    let forced_copy = cfg!(test) && std::env::var("GALLERY_TEST_ARTIST_MOVE_COPY").is_ok();
    let res = if forced_copy {
        Err(std::io::Error::other("forced copy fallback"))
    } else {
        rename_dir_nr(source, target, roots, expected_source_identity)
    };
    match res {
        Ok(()) => Ok(ArtistMoveOutcome {
            renamed: true,
            staged_source: None,
            staged_source_identity: None,
            published_identity: dir_identity(target),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("destination appeared between preview and execute; refusing to proceed")
        }
        Err(e) if forced_copy || copy_fallback_allowed(&e) => {
            if !path_under_authorized_roots(source, roots)
                || !path_under_authorized_roots(target, roots)
            {
                bail!("copy fallback path escaped configured media roots");
            }
            let staging_dst = staging_sibling(target, ".gallery-copy-");
            if let Err(err) = copy_artist_tree_to_staging(source, &staging_dst, roots) {
                record_retained_directory(&staging_dst, source, target, "partial_copy_staging");
                return Err(err.context(format!(
                    "copy staging retained for manual reconciliation: {}",
                    staging_dst.display()
                )));
            }
            if let Err(err) = rename_dir_nr(&staging_dst, target, roots, dir_identity(&staging_dst))
            {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    record_retained_directory(&staging_dst, source, target, "unpublished_staging");
                    bail!("destination appeared between preview and execute; staging retained for manual reconciliation: {}", staging_dst.display());
                }
                return Err(err.into());
            }
            let pub_id = dir_identity(target);
            let staging_src = staging_sibling(source, ".gallery-move-");
            if let Err(err) = rename_dir_nr(source, &staging_src, roots, expected_source_identity) {
                if let Err(ce) = remove_owned_dir(target, pub_id) {
                    record_retained_directory(target, source, target, "published_target_retained");
                    bail!("source retirement failed: {err}; published target retained for manual reconciliation: {ce}");
                }
                return Err(err.into());
            }
            Ok(ArtistMoveOutcome {
                renamed: false,
                staged_source_identity: dir_identity(&staging_src),
                staged_source: Some(staging_src),
                published_identity: pub_id,
            })
        }
        Err(e) => Err(e.into()),
    }
}

fn pending_move_intent_path() -> PathBuf {
    data_dir().join("pending-artist-move.json")
}

fn write_pending_move_intent(artist_id: i64, source: &str, target: &str) -> Result<()> {
    let path = pending_move_intent_path();
    if path.exists() {
        bail!("a pending artist move intent already exists; restart the service to reconcile it first");
    }
    let payload = json!({"artist_id": artist_id, "source": source, "target": target, "created_at": now_unix_i64()});
    atomic_write_bytes(&path, payload.to_string().as_bytes())
}

fn clear_pending_move_intent() {
    let _ = fs::remove_file(pending_move_intent_path());
}

fn archive_unresolved_move_intent(note: &str) {
    let path = pending_move_intent_path();
    if !path.is_file() {
        return;
    }
    let archived = path.with_file_name(format!(
        "pending-artist-move.unresolved-{}.json",
        now_unix_i64()
    ));
    match fs::rename(&path, &archived) {
        Ok(()) => log_error!(
            "artist move intent {note}; archived to {} so later moves are not blocked",
            archived.display()
        ),
        Err(err) => log_error!(
            "artist move intent {note}; could not archive {}: {err}",
            path.display()
        ),
    }
}

fn build_alias_pairs(
    roots: &MediaRoots,
    source_text: &str,
    target_text: &str,
) -> Vec<(String, String)> {
    roots
        .roots
        .iter()
        .enumerate()
        .filter_map(|(i, raw)| {
            let real = roots.real_root_at(i)?;
            let alias = raw.trim_end_matches(['/', '\\']);
            if alias.is_empty() || !path_is_under_root(source_text, real) {
                return None;
            }
            let alias_src = remap_path(source_text, real, alias).filter(|s| s != source_text)?;
            let alias_dst = path_is_under_root(target_text, real)
                .then(|| remap_path(target_text, real, alias))
                .flatten()
                .unwrap_or_else(|| target_text.to_string());
            Some((alias_src, alias_dst))
        })
        .collect()
}

/// Shared transactional DB rewrite for a completed whole-artist tree move (real + virtual aliases).
fn apply_artist_move_db_updates(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    source_text: &str,
    target_text: &str,
) -> Result<i64> {
    let logical_pairs = build_alias_pairs(roots, source_text, target_text);
    let mut prefixes: Vec<(&str, &str)> = vec![(source_text, target_text)];
    prefixes.extend(logical_pairs.iter().map(|(s, t)| (s.as_str(), t.as_str())));

    let tx = crate::db::begin_immediate_tx(conn)?;
    tx.execute(
        "UPDATE artists SET path=?, missing=0, missing_at=NULL WHERE id=?",
        params![target_text, artist_id],
    )?;
    let mut updated = 0;
    for (table, col, aid, touch_ts) in [
        ("items", "file_path", Some(artist_id), false),
        ("scan_seen", "file_path", Some(artist_id), false),
        ("scan_candidates", "file_path", Some(artist_id), false),
        ("artist_link_documents", "file_path", Some(artist_id), false),
        ("move_candidates", "old_path", Some(artist_id), false),
        ("move_candidates", "new_path", Some(artist_id), false),
        ("kemono_subscriptions", "target_dir", Some(artist_id), false),
        ("download_publish_jobs", "target_path", None, false),
        ("kemono_files", "target_path", None, false),
        ("content_groups", "artist_root", None, true),
    ] {
        updated += remap_column_in_tx(&tx, table, col, aid, &prefixes, touch_ts)?;
    }
    if table_has_column(&tx, "netdisk_task_naming", "snapshot")? {
        for (task_id, snap_str) in query_vec(
            &tx,
            "SELECT task_id, snapshot FROM netdisk_task_naming",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )? {
            let Ok(mut val) = serde_json::from_str::<Value>(&snap_str) else {
                continue;
            };
            if val["artist_id"].as_i64() != Some(artist_id) {
                continue;
            }
            let mut changed = false;
            for key in ["artist_path", "target_dir"] {
                if let Some(next) = val[key].as_str().and_then(|p| remap_any(p, &prefixes)) {
                    val[key] = Value::String(next);
                    changed = true;
                }
            }
            if changed {
                tx.execute(
                    "UPDATE netdisk_task_naming SET snapshot=?1 WHERE task_id=?2",
                    params![serde_json::to_string(&val)?, task_id],
                )?;
                updated += 1;
            }
        }
    }
    updated += update_recycle_entries_for_move_multi(&tx, artist_id, &prefixes)?;
    if table_has_column(&tx, "folder_rename_plans", "artist_id")? {
        tx.execute(
            "UPDATE folder_rename_plans
             SET confirmed_at=NULL, confirmation_source='',
                 status=CASE WHEN status='confirmed' THEN 'ready' ELSE status END,
                 target_folder=CASE WHEN status='confirmed' THEN '' ELSE target_folder END,
                 updated_at=strftime('%s','now')
             WHERE artist_id=? AND status NOT IN ('executed','reverted')",
            [artist_id],
        )?;
    }
    tx.commit()?;
    crate::artists::invalidate_artists_cache();
    Ok(updated)
}

/// Startup reconciliation for an interrupted whole-artist folder move.
pub fn reconcile_pending_artist_move(conn: &Connection) -> Value {
    let Ok(raw) = fs::read_to_string(pending_move_intent_path()) else {
        return json!({"reconciled": false});
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            log_error!("artist move intent unreadable, keeping for inspection: {err}");
            return json!({"reconciled": true, "outcome": "unreadable_intent"});
        }
    };
    let (Some(artist_id), Some(source), Some(target)) = (
        parsed["artist_id"].as_i64(),
        parsed["source"].as_str(),
        parsed["target"].as_str(),
    ) else {
        log_error!("artist move intent missing required fields, keeping for inspection");
        return json!({"reconciled": true, "outcome": "unreadable_intent"});
    };
    let outcome = match (Path::new(source).is_dir(), Path::new(target).is_dir()) {
        (false, true) => {
            let roots = crate::media_roots::env_media_roots();
            match crate::pawchive_groups::lock_group_operations(conn, true) {
                Ok(_fence) => {
                    match apply_artist_move_db_updates(conn, &roots, artist_id, source, target) {
                        Ok(updated) => {
                            clear_pending_move_intent();
                            log_info!("artist move rolled forward for artist {artist_id}: {updated} db rows updated");
                            "rolled_forward"
                        }
                        Err(err) => {
                            log_error!("artist move roll-forward failed for artist {artist_id}: {err:#}; intent kept");
                            "roll_forward_failed"
                        }
                    }
                }
                Err(err) => {
                    log_error!("artist move roll-forward deferred (group operations busy): {err}; intent kept");
                    "roll_forward_deferred"
                }
            }
        }
        (true, false) => {
            clear_pending_move_intent();
            log_info!("artist move intent dropped: filesystem was never moved");
            "rolled_back"
        }
        _ => {
            archive_unresolved_move_intent(&format!(
                "needs manual reconciliation: source={source} target={target}"
            ));
            "needs_manual_reconciliation"
        }
    };
    json!({"reconciled": true, "outcome": outcome})
}

fn rollback_artist_move_tree(
    source: &Path,
    target: &Path,
    roots: &MediaRoots,
    outcome: &ArtistMoveOutcome,
    db_err: &anyhow::Error,
) -> Result<()> {
    if outcome.renamed {
        if let Err(rb) = rename_dir_nr(target, source, roots, outcome.published_identity) {
            record_retained_directory(target, source, target, "rollback_retained_target");
            bail!("database update failed: {db_err}; filesystem rollback failed and needs manual reconciliation: {rb}");
        }
        return Ok(());
    }
    let mut errs = Vec::new();
    if let Some(staging) = outcome.staged_source.as_ref() {
        if let Err(rb) = rename_dir_nr(staging, source, roots, outcome.staged_source_identity) {
            errs.push(format!(
                "source rollback failed (staged source: {}): {rb}",
                staging.display()
            ));
        }
    }
    if let Err(ce) = remove_owned_dir(target, outcome.published_identity) {
        errs.push(format!("published target retained: {ce}"));
    }
    if !errs.is_empty() {
        if let Some(s) = outcome.staged_source.as_ref().filter(|s| s.is_dir()) {
            record_retained_directory(s, source, target, "rollback_retained_staging");
        }
        if target.is_dir() {
            record_retained_directory(target, source, target, "rollback_retained_target");
        }
        bail!(
            "database update failed: {db_err}; filesystem rollback needs manual reconciliation: {}",
            errs.join("; ")
        );
    }
    Ok(())
}

pub fn execute_artist_folder_move(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    root_index: usize,
    destination: &str,
) -> Result<Value> {
    let preview = build_move_preview(conn, roots, artist_id, root_index, destination)?;
    if !preview.can_execute {
        bail!("artist folder move has a target or indexed path conflict");
    }
    let (source, target) = (
        PathBuf::from(&preview.source),
        PathBuf::from(&preview.target),
    );
    let _group_fence = crate::pawchive_groups::lock_group_operations(conn, true)?;
    let backup = create_db_backup(conn)?;
    write_pending_move_intent(artist_id, &preview.source, &preview.target)?;
    let outcome = move_artist_tree(&source, &target, roots, preview.source_identity)
        .inspect_err(|_| clear_pending_move_intent())?;
    let updated = match apply_artist_move_db_updates(
        conn,
        roots,
        artist_id,
        &preview.source,
        &preview.target,
    ) {
        Ok(u) => u,
        Err(err) => {
            // Keep pending-artist-move.json on disk until rollback succeeds.
            rollback_artist_move_tree(&source, &target, roots, &outcome, &err)?;
            clear_pending_move_intent();
            return Err(err);
        }
    };
    clear_pending_move_intent();
    let cleanup_error = outcome
        .staged_source
        .and_then(|s| remove_owned_dir(&s, outcome.staged_source_identity).err())
        .map(|e| e.to_string());
    Ok(json!({
        "ok": true,
        "backup": backup,
        "source": preview.source,
        "target": preview.target,
        "updated_paths": updated,
        "cleanup_error": cleanup_error,
        "retained_dirs": prune_retained_directory_records(),
    }))
}

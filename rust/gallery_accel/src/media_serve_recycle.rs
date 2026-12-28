// Recycle-bin targeting and safe file moves for media_serve.
use super::*;

pub(crate) fn is_fnos_volume_segment(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    (lower.starts_with("vol") || lower.starts_with("volume"))
        && lower
            .chars()
            .skip_while(|c| c.is_ascii_alphabetic())
            .all(|c| c.is_ascii_digit())
        && lower.chars().any(|c| c.is_ascii_digit())
}

pub(crate) fn is_fnos_trash_namespace(root: &Path) -> bool {
    normalize_slashes(&root.to_string_lossy()).ends_with("/.@#local/trash")
}

fn join_root_segments(parts: &[&str]) -> PathBuf {
    let mut p = PathBuf::from("/");
    for seg in parts {
        p.push(seg);
    }
    p
}

/// Verified fnOS system trash `(trash_root, rel)` for `/volN/<uid>/...` and `/volN/@team/<name>/...`.
pub(crate) fn fnos_recycle_target(full: &Path) -> Option<(PathBuf, PathBuf)> {
    let logical = normalize_slashes(&full.to_string_lossy());
    let parts: Vec<&str> = logical.split('/').filter(|p| !p.is_empty()).collect();
    for (idx, part) in parts.iter().enumerate() {
        if !is_fnos_volume_segment(part) {
            continue;
        }
        let space_len = if parts.get(idx + 1).copied() == Some("@team")
            && parts.get(idx + 2).is_some_and(|name| !name.is_empty())
        {
            2
        } else if parts
            .get(idx + 1)
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            1
        } else {
            return None;
        };
        if idx + space_len >= parts.len() {
            return None;
        }
        let trash = join_root_segments(&parts[..=idx + space_len])
            .join(".@#local")
            .join("trash");
        let rel: PathBuf = parts[idx + space_len + 1..].iter().collect();
        return Some((trash, rel));
    }
    None
}

/// Same-volume candidate recycle targets ordered by preference.
pub(crate) fn candidate_recycle_targets(
    full: &Path,
    roots: Option<&MediaRoots>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut candidates = Vec::new();
    let logical = normalize_slashes(&full.to_string_lossy());
    let parts: Vec<&str> = logical.split('/').filter(|p| !p.is_empty()).collect();
    let push_dirs = |out: &mut Vec<(PathBuf, PathBuf)>, base: &Path, rel: &Path, names: &[&str]| {
        for name in names {
            let mut p = base.to_path_buf();
            for seg in name.split('/') {
                p.push(seg);
            }
            out.push((p, rel.to_path_buf()));
        }
    };

    // 1. Volume-based trash candidates
    if let Some(idx) = parts.iter().position(|p| is_fnos_volume_segment(p)) {
        let vol_root = join_root_segments(&parts[..=idx]);
        if idx + 1 < parts.len() {
            let user_space = join_root_segments(&parts[..=idx + 1]);
            let rel_from_user: PathBuf = parts[idx + 2..].iter().collect();
            push_dirs(
                &mut candidates,
                &user_space,
                &rel_from_user,
                &[".@#local/trash", ".Recycle_bin", ".recycle"],
            );
            if idx + 2 < parts.len() {
                let user_home = join_root_segments(&parts[..=idx + 2]);
                let rel_from_home: PathBuf = parts[idx + 3..].iter().collect();
                push_dirs(
                    &mut candidates,
                    &user_home,
                    &rel_from_home,
                    &[
                        ".@#local/trash",
                        ".Recycle_bin",
                        ".recycle",
                        ".gallery_recycle",
                    ],
                );
            }
            candidates.push((user_space.join(".gallery_recycle"), rel_from_user));
        }
        let rel_from_vol: PathBuf = parts[idx + 1..].iter().collect();
        push_dirs(
            &mut candidates,
            &vol_root,
            &rel_from_vol,
            &[".@#local/trash", ".Recycle_bin", ".gallery_recycle"],
        );
    }

    // 2. Media root same-volume locations
    if let Some(roots) = roots {
        let canonical_full = safe_canonicalize(full).unwrap_or_else(|_| full.to_path_buf());
        for root_str in roots.allowed_roots() {
            let root_path = PathBuf::from(&root_str);
            let canonical_root =
                safe_canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());
            let matched = if let Ok(rel) = canonical_full.strip_prefix(&canonical_root) {
                Some((canonical_root, rel.to_path_buf()))
            } else if let Ok(rel) = full.strip_prefix(&root_path) {
                Some((root_path, rel.to_path_buf()))
            } else {
                None
            };
            if let Some((root, rel)) = matched {
                push_dirs(
                    &mut candidates,
                    &root,
                    &rel,
                    &[".Recycle_bin", "#recycle", ".recycle", ".gallery_recycle"],
                );
                if let (Some(parent), Some(root_name)) = (root.parent(), root.file_name()) {
                    candidates.push((
                        parent.join(".gallery_recycle"),
                        PathBuf::from(root_name).join(&rel),
                    ));
                }
                break;
            }
        }
    }

    // 3. Same-volume check with DATA_DIR
    let data_recycle = gallery_recycle_dir();
    let data_dir = data_recycle.parent().unwrap_or(&data_recycle);
    let same_volume_as_data = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            matches!(
                (std::fs::metadata(full), std::fs::metadata(data_dir)),
                (Ok(fm), Ok(dm)) if fm.dev() == dm.dev()
            )
        }
        #[cfg(not(unix))]
        {
            full.components().next() == data_dir.components().next()
        }
    };
    if same_volume_as_data {
        let rel = fnos_recycle_target(full)
            .map(|(_, r)| r)
            .unwrap_or_else(|| parts.iter().collect());
        candidates.push((data_recycle, rel));
    }

    let mut deduped = Vec::new();
    for (root, rel) in candidates {
        if !deduped.iter().any(|(r, _)| r == &root) {
            deduped.push((root, rel));
        }
    }
    deduped
}

pub(crate) fn gallery_recycle_dir() -> PathBuf {
    PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into())).join("recycle")
}

fn is_simple_uuid(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn recycle_name_matches_base(base: &str, candidate: &str) -> bool {
    if candidate == base {
        return true;
    }
    let name = match candidate.split_once('_') {
        Some((prefix, tail)) if is_simple_uuid(prefix) => tail,
        _ => candidate,
    };
    if name == base {
        return true;
    }
    let (stem, ext) = base.rsplit_once('.').unwrap_or((base, ""));
    let Some(token) = name.strip_prefix(&format!("{stem}__")) else {
        return false;
    };
    if ext.is_empty() {
        is_simple_uuid(token)
    } else {
        token
            .strip_suffix(&format!(".{ext}"))
            .is_some_and(is_simple_uuid)
    }
}

pub(crate) fn record_recycled_path(
    conn: &rusqlite::Connection,
    id: i64,
    recycled: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE recycle_entries SET recycled_path=? WHERE id=? AND status='moving'",
        rusqlite::params![recycled, id],
    )?;
    Ok(())
}

fn uuid_collision_dest(dest: &Path) -> PathBuf {
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = dest
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}__{}{ext}", uuid::Uuid::new_v4().simple()))
}

fn move_file_no_overwrite_avoiding<F>(
    src: &Path,
    dest: &Path,
    is_occupied: &F,
) -> Result<(PathBuf, Option<String>)>
where
    F: Fn(&Path) -> bool,
{
    let final_dest = if dest.exists() || is_occupied(dest) {
        uuid_collision_dest(dest)
    } else {
        dest.to_path_buf()
    };
    match move_file_exact_impl(src, &final_dest, false) {
        Ok(warning) => Ok((final_dest, warning)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let retry = uuid_collision_dest(dest);
            move_file_exact_impl(src, &retry, false)
                .map(|warning| (retry, warning))
                .map_err(anyhow::Error::from)
        }
        Err(error) => Err(error.into()),
    }
}

fn has_parent_dir_segment(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
        || normalize_slashes(&path.to_string_lossy())
            .split('/')
            .any(|part| part == "..")
}

fn plain_normalized_path(path: &Path) -> String {
    let norm = normalize_slashes(&path.to_string_lossy());
    norm.strip_prefix("//?/")
        .unwrap_or(&norm)
        .trim_end_matches('/')
        .to_string()
}

fn path_starts_with_root(path_trimmed: &str, root_trimmed: &str) -> Option<usize> {
    if path_trimmed.is_empty() || root_trimmed.is_empty() {
        return None;
    }
    let prefix = format!("{root_trimmed}/");
    let matches = {
        #[cfg(windows)]
        {
            path_trimmed
                .to_ascii_lowercase()
                .starts_with(&prefix.to_ascii_lowercase())
        }
        #[cfg(not(windows))]
        {
            path_trimmed.starts_with(&prefix)
        }
    };
    matches.then_some(prefix.len())
}

fn has_symlink_between_root_and_path(path: &Path, root: &Path) -> bool {
    let Some(prefix_len) =
        path_starts_with_root(&plain_normalized_path(path), &plain_normalized_path(root))
    else {
        return false;
    };
    let path_trimmed = plain_normalized_path(path);
    let mut cursor = root.to_path_buf();
    for segment in path_trimmed[prefix_len..]
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
    {
        cursor.push(segment);
        if std::fs::symlink_metadata(&cursor).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn is_symlink_path(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn canonical_path_is_within_existing_root(
    canonical_path: &Path,
    raw_recycled: &Path,
    root: &Path,
) -> bool {
    if is_symlink_path(root) {
        return false;
    }
    let Ok(canon_root) = safe_canonicalize(root) else {
        return false;
    };
    (canonical_path == canon_root || canonical_path.starts_with(&canon_root))
        && !has_symlink_between_root_and_path(raw_recycled, root)
        && !has_symlink_between_root_and_path(canonical_path, &canon_root)
}

fn lexical_path_is_within_root(path: &Path, root: &Path) -> bool {
    path_starts_with_root(&plain_normalized_path(path), &plain_normalized_path(root)).is_some()
        && !is_symlink_path(root)
        && !has_symlink_between_root_and_path(path, root)
}

pub(crate) fn recycle_source_is_trusted(
    recycled: &Path,
    original: &Path,
    roots: Option<&MediaRoots>,
) -> bool {
    if has_parent_dir_segment(recycled) || has_parent_dir_segment(original) {
        return false;
    }
    let mut trusted_roots = vec![gallery_recycle_dir()];
    let mut push_root = |trash: PathBuf| {
        if !trusted_roots.iter().any(|existing| existing == &trash) {
            trusted_roots.push(trash);
        }
    };
    for (trash, _) in candidate_recycle_targets(original, roots) {
        push_root(trash);
    }
    if let Some(roots) = roots {
        for root_str in roots.allowed_roots() {
            let root = PathBuf::from(root_str);
            for folder in [".gallery_recycle", ".recycle", "#recycle", ".Recycle_bin"] {
                push_root(root.join(folder));
            }
        }
    }
    match std::fs::symlink_metadata(recycled) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => safe_canonicalize(recycled)
            .is_ok_and(|canon| {
                trusted_roots
                    .iter()
                    .any(|t| canonical_path_is_within_existing_root(&canon, recycled, t))
            }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => trusted_roots
            .iter()
            .any(|t| lexical_path_is_within_root(recycled, t)),
        _ => false,
    }
}

pub(crate) fn move_file_exact_no_overwrite(src: &Path, dest: &Path) -> std::io::Result<()> {
    move_file_exact_impl(src, dest, false).map(|warning| {
        if let Some(warning) = warning {
            log_error!("media: move completed with source cleanup warning: {warning}");
        }
    })
}

fn move_file_authorized(
    src: &Path,
    dest: &Path,
    roots: &MediaRoots,
    authorize_dest: bool,
) -> std::io::Result<()> {
    let check_path = if authorize_dest { dest } else { src };
    #[cfg(target_os = "linux")]
    {
        let auth = authorized_file_path(check_path, roots, authorize_dest)?;
        let (s, d) = if authorize_dest {
            (src, auth.path.as_path())
        } else {
            (auth.path.as_path(), dest)
        };
        return move_file_exact_no_overwrite(s, d);
    }
    #[cfg(not(target_os = "linux"))]
    {
        if !path_under_authorized_roots(check_path, roots) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        move_file_exact_no_overwrite(src, dest)
    }
}

pub(crate) fn move_file_to_authorized_path_no_overwrite(
    src: &Path,
    dest: &Path,
    roots: &MediaRoots,
) -> std::io::Result<()> {
    move_file_authorized(src, dest, roots, true)
}

pub(crate) fn move_file_from_authorized_path_no_overwrite(
    src: &Path,
    dest: &Path,
    roots: &MediaRoots,
) -> std::io::Result<()> {
    move_file_authorized(src, dest, roots, false)
}

#[cfg(target_os = "linux")]
struct AuthorizedFilePath {
    _parent: std::os::fd::OwnedFd,
    path: PathBuf,
}

#[cfg(target_os = "linux")]
fn authorized_file_path(
    path: &Path,
    roots: &MediaRoots,
    create_parent: bool,
) -> std::io::Result<AuthorizedFilePath> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let root = roots
        .allowed_roots()
        .into_iter()
        .filter_map(|root| PathBuf::from(root).canonicalize().ok())
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied))?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::PermissionDenied))?;
    let file_name = relative
        .file_name()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let open_flags = libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let slash = CString::new("/").unwrap();
    let root_fd = unsafe { libc::open(slash.as_ptr(), open_flags) };
    if root_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut current = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for component in root.strip_prefix("/").unwrap_or(&root).components().chain(
        relative
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .components(),
    ) {
        let std::path::Component::Normal(component) = component else {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        };
        let name = CString::new(component.as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let mut next = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), open_flags) };
        if next < 0
            && create_parent
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound
        {
            if unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o755) } != 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(std::io::Error::last_os_error());
            }
            next = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), open_flags) };
        }
        if next < 0 {
            return Err(std::io::Error::last_os_error());
        }
        current = unsafe { OwnedFd::from_raw_fd(next) };
    }
    let fd_path = PathBuf::from("/proc/self/fd")
        .join(current.as_raw_fd().to_string())
        .join(file_name);
    Ok(AuthorizedFilePath {
        _parent: current,
        path: fd_path,
    })
}

fn finalize_published_move(
    src: &Path,
    dest: &Path,
    source_meta: &std::fs::Metadata,
    copy_reason: Option<String>,
) -> std::io::Result<Option<String>> {
    let created_identity = std::fs::metadata(dest).ok().and_then(|m| file_identity(&m));
    if !same_path_identity(src, source_meta) {
        let _ = remove_created_file(dest, created_identity);
        return Err(std::io::Error::other("source changed during move"));
    }
    let cleanup_warning = match retire_source_if_unchanged(src, source_meta) {
        Ok(warning) => warning,
        Err(error) => {
            let _ = remove_created_file(dest, created_identity);
            return Err(error);
        }
    };
    fsync_parent_dir_best_effort(dest);
    fsync_parent_dir_best_effort(src);
    Ok(merge_move_warnings(copy_reason, cleanup_warning))
}

pub(crate) fn move_file_exact_impl(
    src: &Path,
    dest: &Path,
    force_copy: bool,
) -> std::io::Result<Option<String>> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let source_file = open_source_file(src)?;
    let source_meta = source_file.metadata()?;
    let mut copy_reason = None;
    if !force_copy {
        match std::fs::hard_link(src, dest) {
            Ok(()) => return finalize_published_move(src, dest, &source_meta, None),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Err(error),
            Err(error) => {
                copy_reason = Some(format!("hard link unavailable ({error}); copied instead"));
            }
        }
    }

    let mut from = source_file.try_clone()?;
    let mut to = OpenOptions::new().write(true).create_new(true).open(dest)?;
    let copy_result = std::io::copy(&mut from, &mut to)
        .and_then(|_| to.sync_all())
        .and_then(|_| {
            if from.metadata()?.len() != to.metadata()?.len() {
                return Err(std::io::Error::other("copied file size mismatch"));
            }
            Ok(())
        });
    // Close write handle before any unlink (required on Windows).
    drop(to);
    if let Err(error) = copy_result {
        let _ = remove_created_file(dest, None);
        return Err(error);
    }
    finalize_published_move(src, dest, &source_meta, copy_reason)
}

pub(crate) fn merge_move_warnings(
    copy_reason: Option<String>,
    cleanup_warning: Option<String>,
) -> Option<String> {
    match (copy_reason, cleanup_warning) {
        (Some(reason), Some(warning)) => Some(format!("{reason}; {warning}")),
        (Some(reason), None) => Some(reason),
        (None, warning) => warning,
    }
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(_metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn same_path_identity(path: &Path, expected: &std::fs::Metadata) -> bool {
    let Ok(actual) = std::fs::metadata(path) else {
        return false;
    };
    match (file_identity(expected), file_identity(&actual)) {
        (Some(exp), Some(act)) => exp == act,
        _ => actual.len() == expected.len() && actual.modified().ok() == expected.modified().ok(),
    }
}

#[cfg(target_os = "linux")]
fn open_source_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
}

#[cfg(not(target_os = "linux"))]
fn open_source_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn retire_source_if_unchanged(
    src: &Path,
    expected: &std::fs::Metadata,
) -> std::io::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        return retire_source_if_unchanged_linux(src, expected);
    }
    #[cfg(not(target_os = "linux"))]
    {
        if !same_path_identity(src, expected) {
            return Err(std::io::Error::other("source changed during move"));
        }
        std::fs::remove_file(src).map(|()| None)
    }
}

#[cfg(target_os = "linux")]
fn retire_source_if_unchanged_linux(
    src: &Path,
    expected: &std::fs::Metadata,
) -> std::io::Result<Option<String>> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }

    const RENAME_EXCHANGE: c_uint = 2;
    let parent = src
        .parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let placeholder = parent.join(format!(".gallery-unlink-{}", uuid::Uuid::new_v4().simple()));
    let placeholder_meta = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&placeholder)?
        .metadata()?;
    let placeholder_identity = file_identity(&placeholder_meta);
    let source = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let temporary = CString::new(placeholder.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let exchange = || {
        if unsafe {
            renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                temporary.as_ptr(),
                RENAME_EXCHANGE,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };

    if let Err(error) = exchange() {
        let _ = remove_created_file(&placeholder, placeholder_identity);
        return Err(error);
    }
    if !same_path_identity(&placeholder, expected) {
        let rollback = exchange();
        let _ = remove_created_file(&placeholder, placeholder_identity);
        return match rollback {
            Ok(()) => Err(std::io::Error::other("source changed during move")),
            Err(rollback_error) => Err(std::io::Error::other(format!(
                "source changed during move; source exchange rollback failed: {rollback_error}"
            ))),
        };
    }

    let mut cleanup_warnings = Vec::new();
    if let Err(error) = remove_created_file(&placeholder, file_identity(expected)) {
        cleanup_warnings.push(format!("retired file cleanup failed: {error}"));
    }
    if let Err(error) = remove_created_file(src, placeholder_identity) {
        cleanup_warnings.push(format!("source placeholder cleanup failed: {error}"));
    }
    Ok((!cleanup_warnings.is_empty()).then(|| cleanup_warnings.join("; ")))
}

fn remove_created_file(path: &Path, expected: Option<(u64, u64)>) -> std::io::Result<()> {
    if let Some(expected) = expected {
        if std::fs::metadata(path).ok().and_then(|m| file_identity(&m)) != Some(expected) {
            return Ok(());
        }
    }
    std::fs::remove_file(path)
}

pub(crate) fn fsync_parent_dir_best_effort(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

pub(crate) fn is_fnos_system_trash_path(path: &Path) -> bool {
    let logical = normalize_slashes(&path.to_string_lossy());
    let parts: Vec<&str> = logical.split('/').filter(|p| !p.is_empty()).collect();
    let Some(local_idx) = parts.iter().position(|p| *p == ".@#local") else {
        return false;
    };
    if parts.get(local_idx + 1).copied() != Some("trash") {
        return false;
    }
    let Some(vol_idx) = parts[..local_idx]
        .iter()
        .position(|p| is_fnos_volume_segment(p))
    else {
        return false;
    };
    match &parts[vol_idx + 1..local_idx] {
        [] => true,
        [user] => !user.is_empty() && user.bytes().all(|b| b.is_ascii_digit()),
        [team, name] => *team == "@team" && !name.is_empty(),
        _ => false,
    }
}

pub(crate) const FNOS_TRASH_DESTINATION_UNKNOWN: &str = "fnos-system-trash-destination-unknown";

#[cfg(target_os = "linux")]
pub(crate) fn try_fnos_system_recycle(
    full: &Path,
    trash_root: &Path,
    rel: &Path,
) -> std::io::Result<PathBuf> {
    if !Path::new("/dev/trim-trashbin").exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "/dev/trim-trashbin device node not found; kernel does not support fnOS trim_do_trashbin",
        ));
    }
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(full.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let flags = if full.is_dir() { libc::AT_REMOVEDIR } else { 0 };
    let dest = trash_root.join(rel);
    if dest.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "fnOS system trash already holds '{}'; deferring to app recycle",
                dest.display()
            ),
        ));
    }
    // -7126 is fnOS kernel magic dfd for trim_do_trashbin.
    let ret = unsafe { libc::unlinkat(-7126, c_path.as_ptr(), flags) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    fsync_parent_dir_best_effort(full);
    if !dest.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "{FNOS_TRASH_DESTINATION_UNKNOWN}: unlinkat(-7126) returned 0 but target '{}' does not exist",
                dest.display()
            ),
        ));
    }
    Ok(dest)
}

pub(crate) fn is_recycle_destination_restorable(
    recycled: &Path,
    used_fnos_system_trash: bool,
) -> bool {
    !used_fnos_system_trash && !is_fnos_system_trash_path(recycled)
}

pub(crate) fn move_into_recycle(
    full: &Path,
    roots: Option<&MediaRoots>,
    prefer_system: bool,
) -> Result<(PathBuf, Option<String>)> {
    let (dest, warning, _) = move_into_recycle_detailed(full, roots, prefer_system)?;
    Ok((dest, warning))
}

pub(crate) fn move_into_recycle_detailed(
    full: &Path,
    roots: Option<&MediaRoots>,
    prefer_system: bool,
) -> Result<(PathBuf, Option<String>, bool)> {
    move_into_recycle_detailed_avoiding(full, roots, prefer_system, |_| false)
}

fn move_into_recycle_detailed_avoiding<F>(
    full: &Path,
    roots: Option<&MediaRoots>,
    prefer_system: bool,
    is_occupied: F,
) -> Result<(PathBuf, Option<String>, bool)>
where
    F: Fn(&Path) -> bool,
{
    let _ = prefer_system;
    let base = match path_file_name_string(full) {
        s if !s.is_empty() => s,
        _ => "file".into(),
    };

    #[cfg(target_os = "linux")]
    if prefer_system {
        if let Some((trash_root, rel)) = fnos_recycle_target(full) {
            if !rel.as_os_str().is_empty() {
                match try_fnos_system_recycle(full, &trash_root, &rel) {
                    Ok(dest) => return Ok((dest, None, true)),
                    Err(err) => {
                        if err.to_string().contains(FNOS_TRASH_DESTINATION_UNKNOWN) {
                            return Err(err.into());
                        }
                        log_info!(
                            "media: fnOS system recycle via magic dfd failed for {}: {err}; falling back to standard recycle",
                            full.display()
                        );
                    }
                }
            }
        }
    }

    let try_move = |dest: PathBuf| {
        move_file_no_overwrite_avoiding(full, &dest, &is_occupied)
            .ok()
            .map(|(d, w)| (d, w, false))
    };
    for (trash_root, rel) in candidate_recycle_targets(full, roots) {
        if is_fnos_trash_namespace(&trash_root) {
            continue;
        }
        if !rel.as_os_str().is_empty() {
            if let Some(hit) = try_move(trash_root.join(&rel)) {
                return Ok(hit);
            }
        }
        if let Some(hit) = try_move(trash_root.join(&base)) {
            return Ok(hit);
        }
    }

    let recycle = gallery_recycle_dir();
    std::fs::create_dir_all(&recycle)?;
    if let Some((_, rel)) = fnos_recycle_target(full).filter(|(_, r)| !r.as_os_str().is_empty()) {
        if let Some(hit) = try_move(recycle.join(&rel)) {
            return Ok(hit);
        }
    }
    let flat = recycle.join(format!("{}_{base}", uuid::Uuid::new_v4().simple()));
    let (dest, warning) = move_file_no_overwrite_avoiding(full, &flat, &is_occupied)?;
    Ok((dest, warning, false))
}

pub fn delete_item_to_recycle(
    conn: &rusqlite::Connection,
    path: &str,
    roots: &MediaRoots,
) -> Result<Value, (StatusCode, Value)> {
    let ctx = crate::recycle::RecycleBatchContext::prepare(conn).map_err(internal)?;
    delete_item_to_recycle_with_ctx(conn, path, roots, &ctx, false)
}

pub fn delete_item_to_recycle_with_ctx(
    conn: &rusqlite::Connection,
    path: &str,
    roots: &MediaRoots,
    ctx: &crate::recycle::RecycleBatchContext,
    defer_post_hooks: bool,
) -> Result<Value, (StatusCode, Value)> {
    let full = resolve_allowed_path(path, roots)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    if !full.is_file() {
        return Err(err_json(StatusCode::NOT_FOUND, "file not found"));
    }
    let variants = path_variants(path, &full, roots);
    let item_id = lookup_active_item_id(conn, &variants)
        .map_err(internal)?
        .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "file is not an active library item"))?;

    let (mut item_snapshot, tag_ids, favorite) =
        crate::recycle::capture_item_snapshot_with_ctx(conn, item_id, ctx).map_err(internal)?;
    let (tag_single_refs, non_tag_single_ref_ids) =
        capture_character_ref_snapshot(conn, item_id).map_err(internal)?;
    if let Some(object) = item_snapshot.as_object_mut() {
        object.insert("favorite".to_string(), Value::Bool(favorite));
    }
    let original_s = full.display().to_string();
    let (artist_id, file_path_db, folder_name_db, artist_path_db): (
        i64,
        String,
        String,
        Option<String>,
    ) = conn
        .prepare_cached(
            "SELECT i.artist_id, i.file_path, i.folder_name, a.path
             FROM items i LEFT JOIN artists a ON a.id = i.artist_id
             WHERE i.id = ?",
        )
        .map_err(internal)?
        .query_row([item_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map_err(internal)?;

    // Phase 1: record delete intent as 'moving' before touching disk.
    conn.prepare_cached(
        "INSERT INTO recycle_entries
         (original_item_id, artist_id, original_path, recycled_path, item_snapshot,
          tag_ids_snapshot, tag_single_refs_snapshot, non_tag_single_ref_ids, status)
         VALUES (?,?,?,?,?,?,?,?, 'moving')",
    )
    .map_err(internal)?
    .execute(rusqlite::params![
        item_id,
        artist_id,
        original_s,
        "",
        serde_json::to_string(&item_snapshot).map_err(internal)?,
        serde_json::to_string(&tag_ids).map_err(internal)?,
        &tag_single_refs,
        &non_tag_single_ref_ids,
    ])
    .map_err(internal)?;
    let moving_id = conn.last_insert_rowid();

    // Phase 2: move file into recycle storage.
    let (recycled, move_cleanup_warning, used_fnos_system_trash) =
        match move_into_recycle_detailed_avoiding(&full, Some(roots), ctx.prefer_system, |p| {
            ctx.path_is_recorded(p)
        }) {
            Ok(outcome) => outcome,
            Err(error) => {
                if error.to_string().contains(FNOS_TRASH_DESTINATION_UNKNOWN) {
                    log_error!(
                        "media: delete of {original_s} left the fnOS system trash destination unknown: {error}"
                    );
                    crate::recycle::reconcile_moving_recycle_entries(conn);
                    return Err(internal(anyhow!(
                        "file was moved into the fnOS system trash at an unknown destination; \
                         the recycle record was kept for reconciliation"
                    )));
                }
                let _ = conn.execute(
                    "DELETE FROM recycle_entries WHERE id=? AND status='moving'",
                    rusqlite::params![moving_id],
                );
                return Err(internal(error));
            }
        };
    let recycled_s = recycled.display().to_string();
    if let Err(error) = record_recycled_path(conn, moving_id, &recycled_s) {
        log_error!("media: could not record recycle destination for entry {moving_id}: {error}");
    }
    if let Some(warning) = &move_cleanup_warning {
        log_error!("media: delete of {original_s} completed with cleanup warning: {warning}");
    }

    // Phase 3: finalize recycle entry and delete item row atomically.
    let db_result = crate::model_config::in_immediate_tx(conn, |tx| {
        let changed = tx
            .prepare_cached(
                "UPDATE recycle_entries SET status='recycled', recycled_path=?, last_error=''
                 WHERE id=? AND status='moving'",
            )?
            .execute(rusqlite::params![recycled_s, moving_id])?;
        if changed != 1 {
            return Err(anyhow!("recycle record changed during delete"));
        }
        let deleted_refs = tx
            .prepare_cached(
                "DELETE FROM character_references WHERE item_id=? AND source_type='tag_single'",
            )?
            .execute(rusqlite::params![item_id])? as i64;
        if tx
            .prepare_cached("DELETE FROM items WHERE id=?")?
            .execute(rusqlite::params![item_id])?
            == 0
        {
            return Err(anyhow!("item disappeared during delete"));
        }
        if let Some(folder) = artist_path_db
            .as_deref()
            .and_then(|ap| {
                crate::folder_archive::source_folder_for_item(ap, &file_path_db, &folder_name_db)
            })
            .filter(|f| !f.is_empty())
        {
            let _ = crate::folder_archive::invalidate_plans_after_item_date_change(
                tx,
                artist_id,
                &[folder],
            );
        }
        Ok(deleted_refs)
    });

    match db_result {
        Ok(deleted_refs) => {
            if !defer_post_hooks {
                crate::artists::invalidate_artists_cache();
                if deleted_refs > 0 {
                    let _ = crate::product_ui::rebuild_character_index(conn);
                }
            }
            let restorable = is_recycle_destination_restorable(&recycled, used_fnos_system_trash);
            Ok(json!({
                "ok": true,
                "item_id": item_id,
                "recycled_to": recycled_s,
                "recycle_entry_id": restorable.then_some(moving_id),
                "restorable": restorable,
                "deleted_auto_character_refs": deleted_refs,
                "cleanup_warning": move_cleanup_warning,
            }))
        }
        Err(db_err) => match move_file_exact_no_overwrite(&recycled, &full) {
            Ok(()) => {
                let _ = conn.execute(
                    "DELETE FROM recycle_entries WHERE id=? AND status='moving'",
                    rusqlite::params![moving_id],
                );
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "error": format!("database delete failed; file restored: {db_err}"),
                        "item_id": item_id,
                        "original_path": original_s,
                    }),
                ))
            }
            Err(restore_err) => {
                let error = format!(
                    "database delete failed and restore failed: db={db_err}; restore={restore_err}"
                );
                let recorded = conn
                    .execute(
                        "UPDATE recycle_entries SET status='recycled', recycled_path=?, last_error=?
                         WHERE id=? AND status='moving'",
                        rusqlite::params![recycled_s, error, moving_id],
                    )
                    .is_ok();
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "error": error,
                        "item_id": item_id,
                        "original_path": original_s,
                        "recycled_to": recycled_s,
                        "needs_reconciliation": true,
                        "reconciliation_recorded": recorded,
                    }),
                ))
            }
        },
    }
}

pub fn delete_to_recycle(
    path: &str,
    roots: &MediaRoots,
    conn: &rusqlite::Connection,
) -> Result<Value, (StatusCode, Value)> {
    delete_item_to_recycle(conn, path, roots)
}

fn insert_path_keys(set: &mut HashSet<String>, raw_path: &str, roots: &MediaRoots) {
    let mut insert = |s: &str| {
        set.insert(normalize_slashes(s));
        set.insert(path_key(s));
    };
    insert(raw_path);
    if let Ok(mapped) = roots.map_to_real(raw_path) {
        insert(&mapped.to_string_lossy());
        if let Ok(canon) = safe_canonicalize(&mapped) {
            insert(&canon.to_string_lossy());
        }
    }
    if let Ok(canon) = safe_canonicalize(Path::new(raw_path)) {
        insert(&canon.to_string_lossy());
    }
}

pub fn delete_folder_to_recycle(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    artist_id: i64,
    folder: &str,
) -> Result<Value, (StatusCode, Value)> {
    let norm_folder = normalize_slashes(folder.trim())
        .trim_matches('/')
        .to_string();
    if norm_folder.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "cannot delete artist root folder",
        ));
    }
    if norm_folder
        .split('/')
        .any(|part| part == ".." || part == "." || part.is_empty())
    {
        return Err(err_json(StatusCode::BAD_REQUEST, "invalid folder path"));
    }
    let artist_path: String =
        query_opt_val(conn, "SELECT path FROM artists WHERE id=?", [artist_id])
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "artist not found"))?;

    let disk_folder_result =
        crate::scan::resolve_scan_scope(&artist_path, Some(&norm_folder), roots);

    let base_virtual = normalize_slashes(&artist_path)
        .trim_end_matches('/')
        .to_string();
    let mut prefixes = vec![format!("{base_virtual}/{norm_folder}/")];
    let mut push_prefix = |p: String| {
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    };
    if let Ok(real) = roots.map_to_real(&artist_path) {
        let base_real = normalize_slashes(&real.to_string_lossy())
            .trim_end_matches('/')
            .to_string();
        push_prefix(format!("{base_real}/{norm_folder}/"));
        for (idx, virt_root) in roots.roots.iter().enumerate() {
            let virt_norm = normalize_slashes(virt_root)
                .trim_end_matches('/')
                .to_string();
            let Some(real_root) = (!virt_norm.is_empty())
                .then(|| roots.real_root_at(idx))
                .flatten()
            else {
                continue;
            };
            let real_norm = normalize_slashes(real_root)
                .trim_end_matches('/')
                .to_string();
            if let Some(suffix) = base_real
                .strip_prefix(&real_norm)
                .filter(|s| s.is_empty() || s.starts_with('/'))
            {
                push_prefix(format!("{virt_norm}{suffix}/{norm_folder}/"));
            }
        }
    }

    let mut item_paths: Vec<(i64, String)> = Vec::new();
    let mut foreign_item_keys = HashSet::new();
    for prefix in &prefixes {
        let trimmed = prefix.trim_end_matches('/');
        let slash_prefix = format!("{trimmed}/");
        let slash_upper = format!("{trimmed}0");
        let bs_trimmed = trimmed.replace('/', "\\");
        let (bs_prefix, bs_upper) = (format!("{bs_trimmed}\\"), format!("{bs_trimmed}]"));
        let (mixed_prefix, mixed_upper) = match trimmed.rfind('/') {
            Some(pos) => {
                let (head, tail) = (&trimmed[..pos], trimmed[pos + 1..].replace('/', "\\"));
                (format!("{head}\\{tail}\\"), format!("{head}\\{tail}]"))
            }
            None => (bs_prefix.clone(), bs_upper.clone()),
        };
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, artist_id, file_path FROM items
                 WHERE (file_path >= ?1 AND file_path < ?2)
                    OR (file_path >= ?3 AND file_path < ?4)
                    OR (file_path >= ?5 AND file_path < ?6)",
            )
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    slash_prefix,
                    slash_upper,
                    bs_prefix,
                    bs_upper,
                    mixed_prefix,
                    mixed_upper,
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        for row in rows {
            let (id, row_artist_id, path) = row.map_err(|e| {
                err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("decode folder item row failed: {e}"),
                )
            })?;
            if !normalize_slashes(&path).starts_with(slash_prefix.as_str()) {
                continue;
            }
            if row_artist_id == Some(artist_id) {
                if !item_paths.iter().any(|(eid, _)| *eid == id) {
                    item_paths.push((id, path));
                }
            } else {
                insert_path_keys(&mut foreign_item_keys, &path, roots);
            }
        }
    }

    if disk_folder_result.is_err() && item_paths.is_empty() {
        return Err(err_json(StatusCode::NOT_FOUND, "folder not found"));
    }

    let (mut recycled_items, mut recycled_loose_files, mut failed) = (0usize, 0usize, 0usize);
    let batch_ctx = crate::recycle::RecycleBatchContext::prepare(conn).map_err(internal)?;
    let mut handled_paths = HashSet::new();
    let mut failed_keys = HashSet::new();
    let mut failed_paths = Vec::new();

    for (_, file_path) in &item_paths {
        match delete_item_to_recycle_with_ctx(conn, file_path, roots, &batch_ctx, true) {
            Ok(_) => {
                recycled_items += 1;
                insert_path_keys(&mut handled_paths, file_path, roots);
            }
            Err(_) => {
                failed += 1;
                insert_path_keys(&mut failed_keys, file_path, roots);
                failed_paths.push(file_path.clone());
            }
        }
    }

    let folder_removed = if let Ok(ref disk_dir) = disk_folder_result {
        if disk_dir.is_dir() {
            let has_key = |set: &HashSet<String>, norm: &str, key: &str| {
                set.contains(norm) || set.contains(key)
            };
            for entry in walkdir::WalkDir::new(disk_dir)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
            {
                let loose_path = entry.path();
                let loose_text = loose_path.to_string_lossy();
                let (loose_norm, loose_key) =
                    (normalize_slashes(&loose_text), path_key(&loose_text));
                if has_key(&handled_paths, &loose_norm, &loose_key)
                    || has_key(&failed_keys, &loose_norm, &loose_key)
                {
                    continue;
                }
                if has_key(&foreign_item_keys, &loose_norm, &loose_key)
                    || move_into_recycle_detailed_avoiding(
                        loose_path,
                        Some(roots),
                        batch_ctx.prefer_system,
                        |p| batch_ctx.path_is_recorded(p),
                    )
                    .is_err()
                {
                    failed += 1;
                    failed_keys.extend([loose_norm, loose_key]);
                    failed_paths.push(loose_text.into_owned());
                } else {
                    recycled_loose_files += 1;
                }
            }
            let mut dirs: Vec<PathBuf> = walkdir::WalkDir::new(disk_dir)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_dir())
                .map(|e| e.into_path())
                .collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for dir in dirs {
                let _ = std::fs::remove_dir(dir);
            }
            !disk_dir.exists()
        } else {
            true
        }
    } else {
        true
    };

    if recycled_items > 0 {
        crate::artists::invalidate_artists_cache();
        crate::db::bump_db_write_generation();
        let _ = crate::product_ui::rebuild_character_index(conn);
        let _ = crate::folder_archive::invalidate_plans_after_item_date_change(
            conn,
            artist_id,
            &[norm_folder],
        );
    }

    Ok(json!({
        "ok": true,
        "recycled_items": recycled_items,
        "recycled_loose_files": recycled_loose_files,
        "failed": failed,
        "failed_paths": failed_paths,
        "folder_removed": folder_removed,
    }))
}

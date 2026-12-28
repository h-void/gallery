//! Path canonicalization (`safe_canonicalize` with ImDisk/UNC fallback),
//! cross-platform atomic FS primitives, empty-directory cleanup, and display path helpers.

use std::fs::{self, File, Metadata};
use std::io::{self, Write};
#[cfg(any(windows, test))]
use std::path::Component;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::media_roots::MediaRoots;

/// Canonical path with fallback when the Windows driver rejects final-path queries
/// (`ERROR_INVALID_FUNCTION(1)` on ImDisk RamDisk, `ERROR_NOT_SUPPORTED(50)` on redirectors).
pub fn safe_canonicalize<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    let path = path.as_ref();
    match path.canonicalize() {
        Ok(p) => Ok(p),
        Err(err) => {
            #[cfg(windows)]
            if is_unsupported_final_path(&err) {
                return fallback_canonicalize(path);
            }
            Err(err)
        }
    }
}

#[cfg(windows)]
fn is_unsupported_final_path(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(1) | Some(50))
}

#[cfg(any(windows, test))]
fn normalize_components(path: &Path) -> io::Result<PathBuf> {
    let _ = fs::metadata(path)?;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut components = Vec::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(Component::Normal(_)) = components.last() {
                    components.pop();
                }
            }
            _ => components.push(c),
        }
    }
    let mut out = PathBuf::new();
    for c in components {
        out.push(c.as_os_str());
    }
    Ok(out)
}

#[cfg(windows)]
fn fallback_canonicalize(path: &Path) -> io::Result<PathBuf> {
    let out = normalize_components(path)?;
    let s = out.to_string_lossy();
    if s.starts_with(r"\\?\") {
        return Ok(out);
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        return Ok(PathBuf::from(format!(r"\\?\UNC\{rest}")));
    }
    Ok(PathBuf::from(format!(r"\\?\{s}")))
}

/// Device and inode pair for open-handle/rename identity verification on Unix.
#[cfg(unix)]
pub fn file_identity(metadata: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
pub fn file_identity(_metadata: &Metadata) -> Option<(u64, u64)> {
    None
}

/// Signed `(st_dev, st_ino)` identity stored in SQLite `items`/`scan_seen`.
pub fn file_identity_i64(metadata: &Metadata) -> Option<(i64, i64)> {
    file_identity(metadata).map(|(dev, ino)| (dev as i64, ino as i64))
}

/// Signed Unix timestamp in seconds, preserving pre-1970 timestamps as negative values.
pub fn system_time_to_unix_secs(time: std::time::SystemTime) -> f64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_secs_f64(),
        Err(err) => -err.duration().as_secs_f64(),
    }
}

/// Signed `mtime` in Unix seconds, falling back to `0.0` only when the OS cannot report `modified()`.
pub fn metadata_mtime_secs(metadata: &Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .map(system_time_to_unix_secs)
        .unwrap_or(0.0)
}

/// Signed `mtime` in Unix nanoseconds, preserving pre-1970 timestamps as negative values.
pub fn metadata_mtime_ns(metadata: &Metadata) -> Option<i128> {
    metadata
        .modified()
        .ok()
        .map(|mtime| match mtime.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(err) => -(err.duration().as_nanos() as i128),
        })
}

/// Linux `renameat2(..., RENAME_NOREPLACE)` wrapper shared by atomic publish and folder archive.
#[cfg(target_os = "linux")]
pub fn renameat2_no_replace(
    source_parent: std::os::raw::c_int,
    source: &std::ffi::CStr,
    target_parent: std::os::raw::c_int,
    target: &std::ffi::CStr,
) -> io::Result<()> {
    use std::os::raw::{c_char, c_int, c_uint};

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }

    const RENAME_NOREPLACE: c_uint = 1;
    if unsafe {
        renameat2(
            source_parent,
            source.as_ptr(),
            target_parent,
            target.as_ptr(),
            RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Atomically rename `source` to `target` without overwriting an existing entry.
#[cfg(target_os = "linux")]
pub fn rename_no_overwrite(source: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dst = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    renameat2_no_replace(libc::AT_FDCWD, &src, libc::AT_FDCWD, &dst)
}

#[cfg(not(target_os = "linux"))]
pub fn rename_no_overwrite(source: &Path, target: &Path) -> io::Result<()> {
    if target.exists() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    fs::rename(source, target)
}

/// Atomically replace `dest` with `tmp` (handling Windows rename-over-existing safely).
pub fn atomic_replace_file(tmp: &Path, dest: &Path) -> Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(_err) if cfg!(windows) && dest.exists() => {
            let prev = dest.with_file_name(format!(
                ".{}.prev-{}",
                dest.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("staging"),
                uuid::Uuid::new_v4().simple()
            ));
            fs::rename(dest, &prev)
                .with_context(|| format!("move existing {} aside", dest.display()))?;
            if let Err(err) = fs::rename(tmp, dest) {
                let _ = fs::rename(&prev, dest);
                let _ = fs::remove_file(tmp);
                return Err(err).with_context(|| format!("replace {}", dest.display()));
            }
            let _ = fs::remove_file(&prev);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(tmp);
            Err(err).with_context(|| format!("rename {} to {}", tmp.display(), dest.display()))
        }
    }
}

fn staging_temp_path(dest: &Path) -> Result<PathBuf> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create parent directory {}", parent.display()))?;
        }
    }
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("staging");
    Ok(dest.with_file_name(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple())))
}

pub fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = staging_temp_path(dest)?;
    let res = (|| -> Result<()> {
        let mut f =
            File::create(&tmp).with_context(|| format!("create temp file {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    atomic_replace_file(&tmp, dest)
}

pub fn atomic_copy_file(src: &Path, dest: &Path) -> Result<u64> {
    let tmp = staging_temp_path(dest)?;
    let res = (|| -> Result<u64> {
        let mut reader =
            File::open(src).with_context(|| format!("open source file {}", src.display()))?;
        let mut writer =
            File::create(&tmp).with_context(|| format!("create temp file {}", tmp.display()))?;
        let copied = io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(copied)
    })();
    let copied = match res {
        Ok(n) => n,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    };
    atomic_replace_file(&tmp, dest)?;
    Ok(copied)
}

pub fn default_label(root: &str) -> String {
    let cleaned = root.trim_end_matches(['/', '\\']);
    Path::new(cleaned)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| cleaned.trim_matches(['/', '\\']).to_string())
}

pub fn display_path(path: &str, roots: &MediaRoots) -> String {
    let normalized = path.replace('\\', "/");
    let mut candidates: Vec<(usize, String)> = Vec::new();
    for (index, root) in roots.roots.iter().enumerate() {
        let root_n = root.replace('\\', "/").trim_end_matches('/').to_string();
        if !root_n.is_empty() {
            candidates.push((index, root_n));
        }
        if let Some(real) = roots.real_root_at(index) {
            let real_n = real.replace('\\', "/").trim_end_matches('/').to_string();
            if !real_n.is_empty() {
                candidates.push((index, real_n));
            }
        }
    }
    candidates.sort_by_key(|(index, root)| (std::cmp::Reverse(root.len()), *index));
    for (index, root) in candidates {
        let label = || {
            roots
                .labels
                .get(index)
                .cloned()
                .unwrap_or_else(|| default_label(&root))
        };
        if normalized == root {
            return label();
        }
        if let Some(suffix) = normalized
            .strip_prefix(&root)
            .and_then(|r| r.strip_prefix('/'))
        {
            let rel = suffix.trim_start_matches('/');
            return if rel.is_empty() {
                label()
            } else {
                format!("{}/{rel}", label())
            };
        }
    }
    path.to_string()
}

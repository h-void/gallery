//! Low-level atomic directory rename and descriptor-pinned filesystem operations.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "linux"))]
use crate::fs_util::rename_no_overwrite;
#[cfg(not(target_os = "linux"))]
use crate::media_roots::path_under_authorized_roots;
use crate::media_roots::MediaRoots;

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CStr, CString, OsStr};
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::raw::c_int;
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    use std::path::{Component, Path, PathBuf};

    use crate::fs_util::{renameat2_no_replace, safe_canonicalize};
    use crate::media_roots::MediaRoots;

    pub(crate) struct AuthorizedDirectory {
        fd: OwnedFd,
    }

    impl AuthorizedDirectory {
        pub(crate) fn as_raw_fd(&self) -> c_int {
            self.fd.as_raw_fd()
        }
    }

    struct RenameHandles {
        src_p: OwnedFd,
        dst_p: OwnedFd,
        src_n: CString,
        dst_n: CString,
        src_dir: OwnedFd,
    }

    impl RenameHandles {
        fn exec(
            &self,
            expected: Option<(u64, u64)>,
            verify: impl FnOnce((u64, u64)) -> io::Result<()>,
            pfx: Option<&str>,
        ) -> io::Result<()> {
            let exp = fd_id(self.src_dir.try_clone()?)?;
            if expected.is_some_and(|e| e != exp) {
                return Err(io::Error::other(
                    "source directory identity changed after preview",
                ));
            }
            renameat2_no_replace(
                self.src_p.as_raw_fd(),
                &self.src_n,
                self.dst_p.as_raw_fd(),
                &self.dst_n,
            )?;
            let Err(err) = verify(exp) else { return Ok(()) };
            match renameat2_no_replace(
                self.dst_p.as_raw_fd(),
                &self.dst_n,
                self.src_p.as_raw_fd(),
                &self.src_n,
            ) {
                Ok(()) => Err(err),
                Err(rb) => Err(io::Error::other(match pfx {
                    Some(p) => format!("{p}: {err}; rollback failed: {rb}"),
                    None => format!("{err}; rollback failed: {rb}"),
                })),
            }
        }
    }

    pub(in crate::folder_archive) struct PreparedArtistRename {
        artist: PathBuf,
        target: PathBuf,
        handles: RenameHandles,
    }

    impl PreparedArtistRename {
        pub(in crate::folder_archive) fn execute(&self) -> io::Result<()> {
            self.handles.exec(
                None,
                |exp| {
                    verify_id(
                        open_rel(&open_absolute_dir(&self.artist)?, &self.target, false)?,
                        exp,
                    )
                },
                Some("renamed directory verification failed"),
            )
        }
    }

    fn cstr(os: &OsStr) -> io::Result<CString> {
        CString::new(os.as_bytes()).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
    }

    fn fd_id(fd: OwnedFd) -> io::Result<(u64, u64)> {
        let m = std::fs::File::from(fd).metadata()?;
        Ok((m.dev(), m.ino()))
    }

    fn verify_id(actual: OwnedFd, expected: (u64, u64)) -> io::Result<()> {
        if fd_id(actual)? != expected {
            return Err(io::Error::other(
                "renamed directory identity changed during operation",
            ));
        }
        Ok(())
    }

    fn open_at(parent: c_int, name: &CStr, access: c_int) -> io::Result<OwnedFd> {
        let flags = access | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    pub(crate) fn open_dir_at(parent: c_int, name: &CStr) -> io::Result<OwnedFd> {
        open_at(parent, name, libc::O_RDONLY)
    }

    pub(in crate::folder_archive) fn open_absolute_dir(path: &Path) -> io::Result<OwnedFd> {
        if !path.is_absolute() {
            return Err(io::Error::from(ErrorKind::InvalidInput));
        }
        open_rel(
            &open_at(libc::AT_FDCWD, c"/", libc::O_PATH)?,
            path.strip_prefix("/").unwrap_or(path),
            false,
        )
    }

    fn open_rel(root: &OwnedFd, rel: &Path, create: bool) -> io::Result<OwnedFd> {
        let mut cur = open_at(root.as_raw_fd(), c".", libc::O_PATH)?;
        for comp in rel.components() {
            let Component::Normal(c) = comp else {
                return Err(io::Error::from(ErrorKind::InvalidInput));
            };
            let name = cstr(c)?;
            cur = match open_at(cur.as_raw_fd(), &name, libc::O_PATH) {
                Ok(fd) => fd,
                Err(e) if create && e.kind() == ErrorKind::NotFound => {
                    if unsafe { libc::mkdirat(cur.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
                        let me = io::Error::last_os_error();
                        if me.kind() != ErrorKind::AlreadyExists {
                            return Err(me);
                        }
                    }
                    open_at(cur.as_raw_fd(), &name, libc::O_PATH)?
                }
                Err(e) => return Err(e),
            };
        }
        Ok(cur)
    }

    fn auth_root_rel(
        path: &Path,
        roots: &MediaRoots,
        allow_root: bool,
    ) -> io::Result<(PathBuf, PathBuf)> {
        roots
            .allowed_roots()
            .into_iter()
            .filter_map(|r| {
                let r = safe_canonicalize(r).ok()?;
                Some((r.clone(), path.strip_prefix(&r).ok()?.to_path_buf()))
            })
            .filter(|(_, rel)| {
                (allow_root || !rel.as_os_str().is_empty())
                    && rel.components().all(|c| matches!(c, Component::Normal(_)))
            })
            .max_by_key(|(r, _)| r.components().count())
            .ok_or_else(|| io::Error::from(ErrorKind::PermissionDenied))
    }

    fn parent_and_name(base: &OwnedFd, rel: &Path, create: bool) -> io::Result<(OwnedFd, CString)> {
        let name = rel
            .file_name()
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        Ok((
            open_rel(base, rel.parent().unwrap_or_else(|| Path::new("")), create)?,
            cstr(name)?,
        ))
    }

    fn auth_parent(
        path: &Path,
        roots: &MediaRoots,
        create: bool,
    ) -> io::Result<(OwnedFd, CString)> {
        let (root, rel) = auth_root_rel(path, roots, false)?;
        parent_and_name(&open_absolute_dir(&root)?, &rel, create)
    }

    pub(crate) fn open_authorized_directory_no_follow(
        path: &Path,
        roots: &MediaRoots,
    ) -> io::Result<AuthorizedDirectory> {
        let (root, rel) = auth_root_rel(path, roots, false)?;
        Ok(AuthorizedDirectory {
            fd: open_rel(&open_absolute_dir(&root)?, &rel, false)?,
        })
    }

    pub(crate) fn create_authorized_directory_no_follow(
        path: &Path,
        roots: &MediaRoots,
    ) -> io::Result<AuthorizedDirectory> {
        let (parent, name) = auth_parent(path, roots, true)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(AuthorizedDirectory {
            fd: open_dir_at(parent.as_raw_fd(), &name)?,
        })
    }

    pub(in crate::folder_archive) fn prepare_artist_dir_rename(
        artist: &Path,
        roots: &MediaRoots,
        source: &str,
        target: &str,
    ) -> io::Result<PreparedArtistRename> {
        let artist = safe_canonicalize(artist)?;
        let (root, rel) = auth_root_rel(&artist, roots, true)?;
        let artist_fd = open_rel(&open_absolute_dir(&root)?, &rel, false)?;
        let target_path = Path::new(target);
        let (src_p, src_n) = parent_and_name(&artist_fd, Path::new(source), false)?;
        let (dst_p, dst_n) = parent_and_name(&artist_fd, target_path, true)?;
        let src_dir = open_dir_at(src_p.as_raw_fd(), &src_n)?;
        Ok(PreparedArtistRename {
            artist,
            target: target_path.to_path_buf(),
            handles: RenameHandles {
                src_p,
                dst_p,
                src_n,
                dst_n,
                src_dir,
            },
        })
    }

    pub(super) fn rename_authorized(
        source: &Path,
        target: &Path,
        roots: &MediaRoots,
        expected: Option<(u64, u64)>,
    ) -> io::Result<()> {
        let (src_p, src_n) = auth_parent(source, roots, false)?;
        let (dst_p, dst_n) = auth_parent(target, roots, true)?;
        let src_dir = open_dir_at(src_p.as_raw_fd(), &src_n)?;
        let handles = RenameHandles {
            src_p,
            dst_p,
            src_n,
            dst_n,
            src_dir,
        };
        handles.exec(
            expected,
            |exp| verify_id(open_dir_at(handles.dst_p.as_raw_fd(), &handles.dst_n)?, exp),
            None,
        )
    }

    pub(super) fn write_denied_parent(source: &Path, target: &Path) -> Option<PathBuf> {
        let denied = |p: &Path| {
            let cs = cstr(p.as_os_str()).ok()?;
            let rc = unsafe {
                libc::faccessat(
                    libc::AT_FDCWD,
                    cs.as_ptr(),
                    libc::W_OK | libc::X_OK,
                    libc::AT_EACCESS,
                )
            };
            (rc != 0 && io::Error::last_os_error().kind() == ErrorKind::PermissionDenied)
                .then(|| p.to_path_buf())
        };
        if let Some(p) = denied(source.parent()?) {
            return Some(p);
        }
        let mut dst_p = target.parent()?;
        while !dst_p.exists() {
            dst_p = dst_p.parent()?;
        }
        denied(dst_p)
    }
}
#[cfg(target_os = "linux")]
pub(super) use linux::prepare_artist_dir_rename;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    create_authorized_directory_no_follow, open_authorized_directory_no_follow, open_dir_at,
};

/// Rename a directory only through no-follow handles rooted in configured
/// media paths, with an optional source identity captured during preview.
pub(crate) fn rename_directory_under_authorized_roots_no_overwrite_expected(
    source: &Path,
    target: &Path,
    roots: &MediaRoots,
    expected_identity: Option<(u64, u64)>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::rename_authorized(source, target, roots, expected_identity)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = expected_identity;
        if !path_under_authorized_roots(source, roots)
            || !path_under_authorized_roots(target, roots)
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        rename_no_overwrite(source, target)
    }
}

pub(super) fn rename_permission_denied_parent(source: &Path, target: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        linux::write_denied_parent(source, target)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (source, target);
        None
    }
}

pub(super) fn rename_artist_dir_no_overwrite(
    artist: &Path,
    roots: &MediaRoots,
    source: &str,
    target: &str,
) -> io::Result<()> {
    let (source_path, target_path) = (artist.join(source), artist.join(target));
    #[cfg(target_os = "linux")]
    prepare_artist_dir_rename(artist, roots, source, target)?.execute()?;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = roots;
        if let Some(parent) = target_path.parent() {
            super::ensure_target_parent_under_artist(parent, artist).map_err(io::Error::other)?;
        }
        rename_no_overwrite(&source_path, &target_path)?;
    }
    crate::media_serve::fsync_parent_dir_best_effort(&source_path);
    crate::media_serve::fsync_parent_dir_best_effort(&target_path);
    Ok(())
}

pub(super) fn rollback_undo_folder_rename(
    artist: &Path,
    roots: &MediaRoots,
    source: &str,
    target: &str,
) -> io::Result<()> {
    rename_artist_dir_no_overwrite(artist, roots, source, target)
}

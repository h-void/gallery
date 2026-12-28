//! SQLite online database backup and backup retention pruning.

use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::json;

use crate::db::{env_parse, now_unix_secs};
use crate::fs_util::{rename_no_overwrite, safe_canonicalize};

const BACKUP_PAGES_PER_STEP: i32 = 500;
const BACKUP_STEP_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

pub(crate) fn backup_retention() -> usize {
    env_parse("DB_BACKUP_RETENTION", 8usize).max(1)
}

pub(crate) fn prune_backup_root(root: &Path, retention: usize) -> Result<usize> {
    std::fs::create_dir_all(root)?;
    let root = safe_canonicalize(root)?;
    let mut entries = std::fs::read_dir(&root)?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            let hidden = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'));
            let real_dir = entry
                .file_type()
                .ok()
                .is_some_and(|ft| ft.is_dir() && !ft.is_symlink());
            (!hidden && real_dir).then_some(path)
        })
        .filter_map(|path| safe_canonicalize(path).ok())
        .filter(|path| {
            path.starts_with(&root)
                && path.file_name().and_then(|n| n.to_str()) != Some("housekeeping")
        })
        .collect::<Vec<_>>();
    entries.sort();
    let remove_count = entries.len().saturating_sub(retention.max(1));
    for path in entries.into_iter().take(remove_count) {
        if path.starts_with(&root) {
            std::fs::remove_dir_all(path)?;
        }
    }
    Ok(remove_count)
}

pub fn create_db_backup(conn: &Connection) -> Result<String> {
    create_db_backup_in(conn, Path::new(""))
}

pub fn create_housekeeping_db_backup(conn: &Connection) -> Result<String> {
    create_db_backup_in(conn, Path::new("housekeeping"))
}

/// Create a consistent online SQLite backup inside `root/<timestamp>[<suffix>]/gallery.db`.
pub(crate) fn create_online_backup_in(
    conn: &Connection,
    root: &Path,
    label_suffix: Option<&str>,
    prune_retention: Option<usize>,
) -> Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let base_label = match label_suffix.map(str::trim).filter(|s| !s.is_empty()) {
        Some(suf) => format!("{ts}-{suf}"),
        None => ts,
    };
    let mut index = 0usize;
    let (dir, temp_dir) = loop {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("-{index}")
        };
        let dir = root.join(format!("{base_label}{suffix}"));
        let temp_dir = root.join(format!(
            ".{base_label}{suffix}.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        if dir.exists() {
            index += 1;
            continue;
        }
        match std::fs::create_dir(&temp_dir) {
            Ok(()) => break (dir, temp_dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => index += 1,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> Result<PathBuf> {
        let dest = temp_dir.join("gallery.db");
        let mut dst = Connection::open(&dest)?;
        let backup = rusqlite::backup::Backup::new(conn, &mut dst)?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_STEP_PAUSE, None)?;
        drop(backup);
        dst.close().map_err(|(_, error)| error)?;
        std::fs::write(
            temp_dir.join("metadata.json"),
            json!({"created_at": now_unix_secs(), "label": base_label}).to_string(),
        )?;
        let mut published = dir;
        let mut publish_index = index;
        loop {
            match rename_no_overwrite(&temp_dir, &published) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    publish_index += 1;
                    published = root.join(format!("{base_label}-{publish_index}"));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(published.join("gallery.db"))
    })();
    let dest = match result {
        Ok(dest) => dest,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return Err(error);
        }
    };
    if let Some(retention) = prune_retention {
        let _ = prune_backup_root(root, retention);
    }
    Ok(dest)
}

fn create_db_backup_in(conn: &Connection, subdir: &Path) -> Result<String> {
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into());
    let mut root = PathBuf::from(data_dir).join("db-backups");
    if !subdir.as_os_str().is_empty() {
        root.push(subdir);
    }
    let dest = create_online_backup_in(conn, &root, None, Some(backup_retention()))?;
    Ok(dest.display().to_string())
}

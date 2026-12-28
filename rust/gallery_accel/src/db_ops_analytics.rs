//! Native SQLite operational diagnostics, safe backup snapshot listing/download
//! resolution, two-phase staged database restore, library insights, and artist covers.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use chrono::TimeZone;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{
    epoch_to_rfc3339, query_scalar, query_vec, sql_placeholders, table_exists_bool, utc_now_iso,
    ClientError,
};
use crate::db_backup::create_online_backup_in;
use crate::fs_util::{
    atomic_copy_file, atomic_replace_file, atomic_write_bytes, safe_canonicalize,
};
use crate::natural_sort::natural_compare;
use crate::pinyin_search::search_text_for_values;
use crate::sfw_filter::{load_sfw_settings, sfw_item_allowed_sql_for_conn};

pub const RESTORE_PENDING_DB_NAME: &str = "gallery.db.restore-pending";
pub const RESTORE_PENDING_MANIFEST_NAME: &str = "gallery.db.restore-pending.json";

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const MAX_QUICK_CHECK_ERRORS: usize = 20;
const MAX_DIR_WALK_ENTRIES: usize = 200_000;
const HOUSEKEEPING_PREFIX: &str = "housekeeping__";

pub type OpsClientError = ClientError;

pub fn ensure_ops_analytics_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS artist_covers (
            artist_id INTEGER PRIMARY KEY,
            item_id INTEGER NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_artist_covers_item_id ON artist_covers(item_id);",
    )
    .context("initialize ops/analytics tables")?;
    Ok(())
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    table_exists_bool(conn, table)
}

fn round_pct(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 || numerator <= 0 {
        return 0.0;
    }
    ((numerator as f64 / denominator as f64 * 100.0).clamp(0.0, 100.0) * 100.0).round() / 100.0
}

pub fn create_online_backup_in_dir(
    conn: &Connection,
    data_dir: &Path,
    label_suffix: Option<&str>,
) -> Result<PathBuf> {
    create_online_backup_in(conn, &data_dir.join("db-backups"), label_suffix, None)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalCheckpointStatus {
    pub busy: i64,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
    pub skipped_readonly: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbDiskUsage {
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbQuickCheckReport {
    pub ok: bool,
    pub quick_check_messages: Vec<String>,
    pub page_count: i64,
    pub freelist_count: i64,
    pub page_size: i64,
    pub db_allocated_bytes: u64,
    pub freelist_bytes: u64,
    pub journal_mode: String,
    pub wal_checkpoint: WalCheckpointStatus,
    pub table_counts: BTreeMap<String, i64>,
    pub disk_usage: DbDiskUsage,
    pub checked_at: String,
    pub elapsed_ms: u64,
}

fn main_db_file_from_connection(conn: &Connection) -> Option<PathBuf> {
    query_vec(conn, "PRAGMA database_list", [], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })
    .ok()?
    .into_iter()
    .find(|(name, file)| name == "main" && !file.trim().is_empty())
    .map(|(_, file)| PathBuf::from(file))
}

fn sidecar_path(base: &Path, ext: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(ext);
    PathBuf::from(os)
}

pub fn compute_sqlite_disk_usage(db_path: Option<&Path>) -> DbDiskUsage {
    let Some(path) = db_path else {
        return DbDiskUsage::default();
    };
    let len = |p: PathBuf| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let db_bytes = len(path.to_path_buf());
    let wal_bytes = len(sidecar_path(path, "-wal"));
    let shm_bytes = len(sidecar_path(path, "-shm"));
    DbDiskUsage {
        db_bytes,
        wal_bytes,
        shm_bytes,
        total_bytes: db_bytes.saturating_add(wal_bytes).saturating_add(shm_bytes),
    }
}

pub fn run_db_quick_check(conn: &Connection) -> Result<DbQuickCheckReport> {
    let resolved = main_db_file_from_connection(conn);
    run_db_quick_check_with_path(conn, resolved.as_deref())
}

fn is_sqlite_schema_changed(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(inner, msg) => {
            inner.code == rusqlite::ErrorCode::SchemaChanged
                || inner.extended_code == rusqlite::ffi::SQLITE_SCHEMA
                || msg
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains("database schema changed"))
        }
        other => other
            .to_string()
            .to_ascii_lowercase()
            .contains("database schema changed"),
    }
}

fn retry_on_schema_changed<T, F>(mut op: F) -> rusqlite::Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    const BACKOFF_MS: [u64; 2] = [25, 50];
    let mut attempt = 0;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if attempt < BACKOFF_MS.len() && is_sqlite_schema_changed(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn run_db_quick_check_with_path(
    conn: &Connection,
    db_path: Option<&Path>,
) -> Result<DbQuickCheckReport> {
    let started = Instant::now();
    let quick_check_sql = format!("PRAGMA quick_check({MAX_QUICK_CHECK_ERRORS})");
    let quick_check_messages = retry_on_schema_changed(|| {
        let mut stmt = conn.prepare(&quick_check_sql)?;
        let messages = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>();
        messages
    })
    .context("execute PRAGMA quick_check")?;
    let ok = quick_check_messages.len() == 1 && quick_check_messages[0].eq_ignore_ascii_case("ok");

    let page_count: i64 = query_scalar(conn, "PRAGMA page_count", []).unwrap_or(0);
    let freelist_count: i64 = query_scalar(conn, "PRAGMA freelist_count", []).unwrap_or(0);
    let page_size: i64 = query_scalar(conn, "PRAGMA page_size", []).unwrap_or(4096);
    let journal_mode: String =
        query_scalar(conn, "PRAGMA journal_mode", []).unwrap_or_else(|_| "unknown".to_string());
    let wal_checkpoint = conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            Ok(WalCheckpointStatus {
                busy: row.get(0)?,
                log_frames: row.get(1)?,
                checkpointed_frames: row.get(2)?,
                skipped_readonly: false,
            })
        })
        .unwrap_or(WalCheckpointStatus {
            busy: 0,
            log_frames: 0,
            checkpointed_frames: 0,
            skipped_readonly: true,
        });

    const CORE_TABLES: &[&str] = &[
        "artists",
        "items",
        "tags",
        "item_tags",
        "item_favorites",
        "characters",
        "character_references",
        "recycle_entries",
        "folder_rename_plans",
        "artist_covers",
        "item_metadata",
        "item_perceptual_hashes",
        "item_stacks",
        "item_content_ratings",
        "item_ratings",
        "pools",
    ];
    let mut table_counts = BTreeMap::new();
    for &table in CORE_TABLES {
        if table_exists(conn, table) {
            let count: i64 =
                query_scalar(conn, &format!("SELECT COUNT(*) FROM \"{table}\""), []).unwrap_or(0);
            table_counts.insert(table.to_string(), count);
        }
    }

    let disk_usage = compute_sqlite_disk_usage(db_path);
    let ps = page_size.max(0) as u64;
    Ok(DbQuickCheckReport {
        ok,
        quick_check_messages,
        page_count,
        freelist_count,
        page_size,
        db_allocated_bytes: (page_count.max(0) as u64).saturating_mul(ps),
        freelist_bytes: (freelist_count.max(0) as u64).saturating_mul(ps),
        journal_mode,
        wal_checkpoint,
        table_counts,
        disk_usage,
        checked_at: utc_now_iso(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbBackupEntry {
    pub filename: String,
    pub rel_path: String,
    pub kind: String,
    pub label: String,
    pub size_bytes: u64,
    pub created_at: f64,
    pub created_at_iso: String,
    pub download_url: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedBackupSnapshot {
    pub canonical_path: PathBuf,
    pub rel_path: String,
    pub download_filename: String,
    pub kind: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedRestoreReport {
    pub schema_version: u32,
    pub staged_at: String,
    pub pending_db: String,
    pub pending_db_path: String,
    pub manifest_path: String,
    pub source_snapshot: String,
    pub source_filename: String,
    pub size_bytes: u64,
    pub blake3: String,
    pub quick_check: String,
    pub safety_backup: Option<String>,
    pub status: String,
}

fn read_snapshot_timestamp(dir_or_file: &Path, db_file: &Path, label: &str) -> f64 {
    if dir_or_file.is_dir() {
        if let Some(ts) = fs::read_to_string(dir_or_file.join("metadata.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("created_at").and_then(Value::as_f64))
        {
            return ts;
        }
    }
    if label.len() >= 15 {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&label[..15], "%Y%m%d-%H%M%S") {
            if let Some(local) = chrono::Local.from_local_datetime(&naive).earliest() {
                return local.timestamp() as f64;
            }
        }
    }
    fs::metadata(db_file)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_safe_segment(seg: &str) -> bool {
    !seg.is_empty()
        && !seg.starts_with('.')
        && !matches!(seg, "." | "..")
        && !seg.contains(['/', '\\', ':', '\0'])
        && !seg.chars().any(char::is_control)
}

fn has_db_ext(path_or_name: &str) -> bool {
    path_or_name.to_ascii_lowercase().ends_with(".db")
}

fn scan_backup_bucket(
    bucket_dir: &Path,
    canonical_root: &Path,
    kind: &str,
    out: &mut Vec<DbBackupEntry>,
) -> Result<()> {
    let entries = match fs::read_dir(bucket_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let is_hk = kind == "housekeeping";
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_safe_segment(name) || (!is_hk && name == "housekeeping") {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let (db_file, ts_source, label, rel_path, filename, size_bytes) = if ft.is_file() {
            if !has_db_ext(name) {
                continue;
            }
            let Ok(canon) = safe_canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(canonical_root) {
                continue;
            }
            let Ok(meta) = fs::metadata(&canon) else {
                continue;
            };
            let label = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(name)
                .to_string();
            let rel = if is_hk {
                format!("housekeeping/{name}")
            } else {
                name.to_string()
            };
            let fname = if is_hk {
                format!("{HOUSEKEEPING_PREFIX}{name}")
            } else {
                name.to_string()
            };
            (canon.clone(), canon, label, rel, fname, meta.len())
        } else if ft.is_dir() {
            let db_file = path.join("gallery.db");
            let Ok(meta) = fs::symlink_metadata(&db_file) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let Ok(canon) = safe_canonicalize(&db_file) else {
                continue;
            };
            if !canon.starts_with(canonical_root) {
                continue;
            }
            let rel = if is_hk {
                format!("housekeeping/{name}/gallery.db")
            } else {
                format!("{name}/gallery.db")
            };
            let fname = if is_hk {
                format!("{HOUSEKEEPING_PREFIX}{name}.db")
            } else {
                format!("{name}.db")
            };
            let label = name.to_string();
            (canon, path, label, rel, fname, meta.len())
        } else {
            continue;
        };
        let created_at = read_snapshot_timestamp(&ts_source, &db_file, &label);
        out.push(DbBackupEntry {
            download_url: format!("/api/ops/db/backups/{filename}/download"),
            filename,
            rel_path,
            kind: kind.to_string(),
            label,
            size_bytes,
            created_at,
            created_at_iso: epoch_to_rfc3339(created_at),
        });
    }
    Ok(())
}

pub fn list_db_backups(data_dir: &Path) -> Result<Vec<DbBackupEntry>> {
    let backups_root = data_dir.join("db-backups");
    if !backups_root.is_dir() {
        return Ok(Vec::new());
    }
    let canonical_root = safe_canonicalize(&backups_root)?;
    let mut entries = Vec::new();
    scan_backup_bucket(&canonical_root, &canonical_root, "regular", &mut entries)?;
    scan_backup_bucket(
        &canonical_root.join("housekeeping"),
        &canonical_root,
        "housekeeping",
        &mut entries,
    )?;
    entries.sort_by(|a, b| {
        b.created_at
            .total_cmp(&a.created_at)
            .then_with(|| b.filename.cmp(&a.filename))
    });
    Ok(entries)
}

fn verify_contained_db_file(
    canonical_root: &Path,
    candidate: &Path,
    rel_path: String,
    download_filename: String,
    kind: &str,
) -> Result<ResolvedBackupSnapshot> {
    let meta = fs::symlink_metadata(candidate)
        .map_err(|_| anyhow!(OpsClientError::not_found("backup snapshot not found")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(anyhow!(OpsClientError::bad_request(
            "backup snapshot must be a regular .db file (symlinks are refused)"
        )));
    }
    if !candidate
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("db"))
    {
        return Err(anyhow!(OpsClientError::bad_request(
            "only .db backup snapshot files are permitted"
        )));
    }
    let canonical_path = safe_canonicalize(candidate)
        .map_err(|_| anyhow!(OpsClientError::not_found("backup snapshot not found")))?;
    if !canonical_path.starts_with(canonical_root) {
        return Err(anyhow!(OpsClientError::bad_request(
            "backup path escapes db-backups root"
        )));
    }
    if let Ok(rel) = candidate.strip_prefix(canonical_root) {
        let mut cursor = canonical_root.to_path_buf();
        for comp in rel.components() {
            cursor.push(comp);
            let sym_meta = fs::symlink_metadata(&cursor)
                .map_err(|_| anyhow!(OpsClientError::not_found("backup snapshot not found")))?;
            if sym_meta.file_type().is_symlink() {
                return Err(anyhow!(OpsClientError::bad_request(
                    "symlinked backup paths are refused"
                )));
            }
        }
    }
    Ok(ResolvedBackupSnapshot {
        canonical_path,
        rel_path,
        download_filename,
        kind: kind.to_string(),
        size_bytes: meta.len(),
    })
}

pub fn resolve_safe_backup_path(
    data_dir: &Path,
    snapshot_ref: &str,
) -> Result<ResolvedBackupSnapshot> {
    let raw = snapshot_ref.trim();
    if raw.is_empty() {
        return Err(anyhow!(OpsClientError::bad_request(
            "backup filename must not be empty"
        )));
    }
    if raw.contains(['\0', '\\', ':'])
        || raw.starts_with('/')
        || raw.contains("..")
        || raw.chars().any(char::is_control)
    {
        return Err(anyhow!(OpsClientError::bad_request(
            "invalid backup path: traversal or forbidden characters detected"
        )));
    }
    let backups_root = data_dir.join("db-backups");
    if !backups_root.is_dir() {
        return Err(anyhow!(OpsClientError::not_found(
            "db-backups directory does not exist"
        )));
    }
    let canonical_root = safe_canonicalize(&backups_root)?;
    let segments: Vec<&str> = raw.split('/').collect();
    if segments.is_empty() || segments.len() > 3 || segments.iter().any(|s| !is_safe_segment(s)) {
        return Err(anyhow!(OpsClientError::bad_request(
            "invalid backup path structure"
        )));
    }
    for seg in &segments {
        let mut comps = Path::new(seg).components();
        if !matches!(
            (comps.next(), comps.next()),
            (Some(Component::Normal(_)), None)
        ) {
            return Err(anyhow!(OpsClientError::bad_request(
                "invalid backup path segment"
            )));
        }
    }
    if !has_db_ext(segments.last().copied().unwrap_or("")) {
        return Err(anyhow!(OpsClientError::bad_request(
            "only .db backup snapshot files are permitted"
        )));
    }

    match segments.as_slice() {
        [token] => {
            let (is_hk, base_name) = match token.strip_prefix(HOUSEKEEPING_PREFIX) {
                Some(rest) if is_safe_segment(rest) => (true, rest),
                Some(_) => {
                    return Err(anyhow!(OpsClientError::bad_request(
                        "invalid housekeeping backup filename"
                    )));
                }
                None => (false, *token),
            };
            let kind = if is_hk { "housekeeping" } else { "regular" };
            let bucket = if is_hk {
                canonical_root.join("housekeeping")
            } else {
                canonical_root.clone()
            };
            let rel_prefix = if is_hk { "housekeeping/" } else { "" };
            let flat = bucket.join(base_name);
            if flat.exists() {
                return verify_contained_db_file(
                    &canonical_root,
                    &flat,
                    format!("{rel_prefix}{base_name}"),
                    token.to_string(),
                    kind,
                );
            }
            let stem = &base_name[..base_name.len() - 3];
            if is_safe_segment(stem) && (is_hk || stem != "housekeeping") {
                let nested = bucket.join(stem).join("gallery.db");
                if nested.exists() {
                    return verify_contained_db_file(
                        &canonical_root,
                        &nested,
                        format!("{rel_prefix}{stem}/gallery.db"),
                        token.to_string(),
                        kind,
                    );
                }
            }
            Err(anyhow!(OpsClientError::not_found(
                "backup snapshot not found"
            )))
        }
        [first, second] => {
            let (kind, download_filename) = if *first == "housekeeping" {
                ("housekeeping", format!("{HOUSEKEEPING_PREFIX}{second}"))
            } else if second.eq_ignore_ascii_case("gallery.db") {
                ("regular", format!("{first}.db"))
            } else {
                ("regular", (*second).to_string())
            };
            verify_contained_db_file(
                &canonical_root,
                &canonical_root.join(first).join(second),
                format!("{first}/{second}"),
                download_filename,
                kind,
            )
        }
        [first, second, third] => {
            if *first != "housekeeping" {
                return Err(anyhow!(OpsClientError::bad_request(
                    "nested backup path is only allowed under db-backups/housekeeping/"
                )));
            }
            let download_filename = if third.eq_ignore_ascii_case("gallery.db") {
                format!("{HOUSEKEEPING_PREFIX}{second}.db")
            } else {
                format!("{HOUSEKEEPING_PREFIX}{third}")
            };
            verify_contained_db_file(
                &canonical_root,
                &canonical_root.join(first).join(second).join(third),
                format!("{first}/{second}/{third}"),
                download_filename,
                "housekeeping",
            )
        }
        _ => Err(anyhow!(OpsClientError::bad_request(
            "invalid backup path structure"
        ))),
    }
}

fn validate_sqlite_snapshot_candidate(path: &Path) -> Result<(u64, String)> {
    let meta = fs::metadata(path)
        .with_context(|| format!("stat candidate snapshot {}", path.display()))?;
    if !meta.is_file() || meta.len() < SQLITE_HEADER_MAGIC.len() as u64 {
        return Err(anyhow!(OpsClientError::bad_request(
            "candidate snapshot is empty or not a valid SQLite database file"
        )));
    }
    let mut header = [0u8; 16];
    let mut file = File::open(path)?;
    file.read_exact(&mut header)?;
    if &header != SQLITE_HEADER_MAGIC {
        return Err(anyhow!(OpsClientError::bad_request(
            "candidate snapshot does not have a valid SQLite3 file header"
        )));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&header);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize().to_hex().to_string();
    drop(file);

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let candidate_conn = Connection::open_with_flags(path, flags).map_err(|err| {
        anyhow!(OpsClientError::bad_request(format!(
            "failed to open candidate snapshot as SQLite DB: {err}"
        )))
    })?;
    let messages = query_vec(&candidate_conn, "PRAGMA quick_check(5)", [], |row| {
        row.get::<_, String>(0)
    })
    .map_err(|err| {
        anyhow!(OpsClientError::bad_request(format!(
            "candidate snapshot failed PRAGMA quick_check: {err}"
        )))
    })?;
    if messages.len() != 1 || !messages[0].eq_ignore_ascii_case("ok") {
        return Err(anyhow!(OpsClientError::bad_request(format!(
            "candidate snapshot failed integrity quick_check: {}",
            messages.join("; ")
        ))));
    }
    if !table_exists(&candidate_conn, "artists") || !table_exists(&candidate_conn, "items") {
        return Err(anyhow!(OpsClientError::bad_request(
            "candidate snapshot is missing core gallery tables (artists/items)"
        )));
    }
    Ok((meta.len(), digest))
}

pub fn stage_db_restore(data_dir: &Path, snapshot_path: &str) -> Result<StagedRestoreReport> {
    stage_db_restore_with_conn(None, data_dir, snapshot_path)
}

pub fn stage_db_restore_with_conn(
    live_conn: Option<&Connection>,
    data_dir: &Path,
    snapshot_ref: &str,
) -> Result<StagedRestoreReport> {
    let resolved = resolve_safe_backup_path(data_dir, snapshot_ref)?;
    let (size_bytes, blake3_hex) = validate_sqlite_snapshot_candidate(&resolved.canonical_path)?;

    let safety_backup = if let Some(conn) = live_conn {
        let saved = create_online_backup_in_dir(conn, data_dir, Some("pre-restore"))
            .context("create pre-restore online safety backup")?;
        Some(relative_backup_display(data_dir, &saved))
    } else {
        let live_db = data_dir.join("gallery.db");
        if live_db.is_file() {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let opened = Connection::open_with_flags(&live_db, flags)
                .context("open current gallery.db for pre-restore safety backup")?;
            let saved = create_online_backup_in_dir(&opened, data_dir, Some("pre-restore"))
                .context("create pre-restore online safety backup")?;
            Some(relative_backup_display(data_dir, &saved))
        } else {
            None
        }
    };

    let pending_db_path = data_dir.join(RESTORE_PENDING_DB_NAME);
    let copied = atomic_copy_file(&resolved.canonical_path, &pending_db_path)
        .context("stage restore-pending database file")?;
    if copied != size_bytes {
        let _ = fs::remove_file(&pending_db_path);
        return Err(anyhow!(
            "staged restore size mismatch (expected {size_bytes}, copied {copied})"
        ));
    }

    let manifest_path = data_dir.join(RESTORE_PENDING_MANIFEST_NAME);
    let report = StagedRestoreReport {
        schema_version: 1,
        staged_at: utc_now_iso(),
        pending_db: RESTORE_PENDING_DB_NAME.to_string(),
        pending_db_path: pending_db_path.display().to_string(),
        manifest_path: manifest_path.display().to_string(),
        source_snapshot: resolved.rel_path,
        source_filename: resolved.download_filename,
        size_bytes,
        blake3: blake3_hex,
        quick_check: "ok".to_string(),
        safety_backup,
        status: "pending_restart".to_string(),
    };
    atomic_write_bytes(&manifest_path, &serde_json::to_vec_pretty(&report)?)
        .context("write restore-pending manifest JSON")?;
    Ok(report)
}

fn relative_backup_display(data_dir: &Path, saved_path: &Path) -> String {
    saved_path
        .strip_prefix(data_dir.join("db-backups"))
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| saved_path.display().to_string())
}

pub fn read_pending_restore_manifest(data_dir: &Path) -> Option<Value> {
    let pending_db = data_dir.join(RESTORE_PENDING_DB_NAME);
    let manifest_path = data_dir.join(RESTORE_PENDING_MANIFEST_NAME);
    if !pending_db.is_file() || !manifest_path.is_file() {
        return None;
    }
    serde_json::from_str(&fs::read_to_string(&manifest_path).ok()?).ok()
}

pub fn apply_pending_db_restore_if_present(
    db_path: &Path,
    data_dir: &Path,
) -> Result<Option<Value>> {
    let pending_db = data_dir.join(RESTORE_PENDING_DB_NAME);
    if !pending_db.is_file() {
        return Ok(None);
    }
    let manifest_path = data_dir.join(RESTORE_PENDING_MANIFEST_NAME);
    let manifest: Option<StagedRestoreReport> = fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let (_size, actual_blake3) = validate_sqlite_snapshot_candidate(&pending_db)?;
    if let Some(ref m) = manifest {
        if !m.blake3.is_empty() && !m.blake3.eq_ignore_ascii_case(&actual_blake3) {
            return Err(anyhow!(
                "staged restore-pending checksum mismatch; refusing cutover"
            ));
        }
    }
    for ext in ["-wal", "-shm"] {
        let sidecar = sidecar_path(db_path, ext);
        if sidecar.exists() {
            let _ = fs::remove_file(&sidecar);
        }
    }
    atomic_replace_file(&pending_db, db_path)
        .with_context(|| format!("swap staged restore into {}", db_path.display()))?;
    let _ = fs::remove_file(&manifest_path);
    Ok(Some(json!({
        "applied": true,
        "applied_at": utc_now_iso(),
        "blake3": actual_blake3,
        "source_snapshot": manifest.map(|m| m.source_snapshot),
    })))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySummaryTotals {
    pub total_artists: i64,
    pub active_artists: i64,
    pub missing_artists: i64,
    pub total_items: i64,
    pub missing_items: i64,
    pub total_media_bytes: i64,
    pub tagged_items: i64,
    pub untagged_items: i64,
    pub dated_items: i64,
    pub undated_items: i64,
    pub archived_items: i64,
    pub favorite_items: i64,
    pub hashed_items: i64,
    pub dimensioned_items: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryCompleteness {
    pub tagged_pct: f64,
    pub dated_pct: f64,
    pub archived_pct: f64,
    pub hashed_pct: f64,
    pub dimensions_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopArtistInsight {
    pub artist_id: i64,
    pub name: String,
    pub item_count: i64,
    pub total_bytes: i64,
    pub tagged_count: i64,
    pub untagged_count: i64,
    pub tagged_pct: f64,
    pub latest_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistributionBucket {
    pub key: String,
    pub count: i64,
    pub total_bytes: i64,
    pub pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YearTimelineBucket {
    pub year: String,
    pub count: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageBreakdown {
    pub data_dir_total_bytes: u64,
    pub db_bytes: u64,
    pub db_backups_bytes: u64,
    pub recycle_bytes: u64,
    pub exports_bytes: u64,
    pub logs_bytes: u64,
    pub other_data_bytes: u64,
    pub cache_dir_total_bytes: u64,
    pub media_total_bytes: u64,
    pub walk_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryOverviewStats {
    pub summary: LibrarySummaryTotals,
    pub completeness: LibraryCompleteness,
    pub top_artists: Vec<TopArtistInsight>,
    pub media_type_distribution: Vec<DistributionBucket>,
    pub extension_distribution: Vec<DistributionBucket>,
    pub year_distribution: Vec<YearTimelineBucket>,
    pub storage: StorageBreakdown,
    pub generated_at: String,
}

fn dir_size_bounded(root: &Path, skip_subdir: Option<&Path>) -> (u64, bool) {
    if !root.exists() {
        return (0, false);
    }
    let canon_skip = skip_subdir.and_then(|p| safe_canonicalize(p).ok());
    let (mut total, mut visited, mut truncated) = (0u64, 0usize, false);
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        visited += 1;
        if visited > MAX_DIR_WALK_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if let Some(ref skip) = canon_skip {
            if safe_canonicalize(entry.path()).is_ok_and(|c| c.starts_with(skip)) {
                continue;
            }
        }
        if entry.file_type().is_file() {
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    (total, truncated)
}

fn compute_storage_breakdown(
    data_dir: &Path,
    cache_dir: Option<&Path>,
    db_path: Option<&Path>,
    media_total_bytes: u64,
) -> StorageBreakdown {
    let default_db_path = data_dir.join("gallery.db");
    let db_usage = compute_sqlite_disk_usage(Some(db_path.unwrap_or(&default_db_path)));
    let (db_backups_bytes, t1) = dir_size_bounded(&data_dir.join("db-backups"), None);
    let (recycle_bytes, t2) = dir_size_bounded(&data_dir.join("recycle"), None);
    let (exports_bytes, t3) = dir_size_bounded(&data_dir.join("exports"), None);
    let (logs_bytes, t4) = dir_size_bounded(&data_dir.join("logs"), None);
    let effective_cache_dir = cache_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| data_dir.join("cache"));
    let (cache_dir_total_bytes, t5) = dir_size_bounded(&effective_cache_dir, None);
    let cache_inside_data = match (
        safe_canonicalize(data_dir).ok(),
        safe_canonicalize(&effective_cache_dir).ok(),
    ) {
        (Some(d), Some(c)) => c.starts_with(&d) && c != d,
        _ => false,
    };
    let (data_dir_total_bytes, t6) = dir_size_bounded(
        data_dir,
        cache_inside_data.then_some(effective_cache_dir.as_path()),
    );
    let accounted = db_usage
        .total_bytes
        .saturating_add(db_backups_bytes)
        .saturating_add(recycle_bytes)
        .saturating_add(exports_bytes)
        .saturating_add(logs_bytes);
    StorageBreakdown {
        data_dir_total_bytes,
        db_bytes: db_usage.total_bytes,
        db_backups_bytes,
        recycle_bytes,
        exports_bytes,
        logs_bytes,
        other_data_bytes: data_dir_total_bytes.saturating_sub(accounted),
        cache_dir_total_bytes,
        media_total_bytes,
        walk_truncated: t1 || t2 || t3 || t4 || t5 || t6,
    }
}

pub fn library_overview_stats(
    conn: &Connection,
    data_dir: &Path,
    cache_dir: Option<&Path>,
) -> Result<LibraryOverviewStats> {
    let (total_artists, active_artists, missing_artists): (i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN missing = 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN missing != 0 THEN 1 ELSE 0 END), 0)
         FROM artists",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let (
        total_items,
        missing_items,
        total_media_bytes,
        dated_items,
        archived_items,
        hashed_items,
        dimensioned_items,
    ): (i64, i64, i64, i64, i64, i64, i64) = conn.query_row(
        "SELECT
             COALESCE(SUM(CASE WHEN missing = 0 THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing != 0 THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing = 0 THEN file_size ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing = 0 AND date != '' AND SUBSTR(date, 1, 4) != '0000' THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing = 0 AND (is_archive = 1 OR media_type = 'archive') THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing = 0 AND hash_status = 'done' AND content_hash != '' THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN missing = 0 AND width > 0 AND height > 0 THEN 1 ELSE 0 END), 0)
         FROM items",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
    )?;
    let tagged_items: i64 = query_scalar(
        conn,
        "SELECT COUNT(*) FROM (SELECT DISTINCT it.item_id FROM item_tags it JOIN items i ON i.id = it.item_id WHERE i.missing = 0)",
        [],
    )?;
    let favorite_items: i64 = if table_exists(conn, "item_favorites") {
        query_scalar(
            conn,
            "SELECT COUNT(*) FROM item_favorites f JOIN items i ON i.id = f.item_id WHERE i.missing = 0",
            [],
        )?
    } else {
        0
    };

    let raw_top = query_vec(
        conn,
        "SELECT a.id, a.name, COUNT(i.id) AS item_count, COALESCE(SUM(i.file_size), 0) AS total_bytes,
                COALESCE(MAX(CASE WHEN i.date != '' AND SUBSTR(i.date, 1, 4) != '0000' THEN i.date ELSE '' END), '')
         FROM artists a
         JOIN items i ON i.artist_id = a.id AND i.missing = 0
         WHERE a.missing = 0
         GROUP BY a.id, a.name
         ORDER BY item_count DESC, total_bytes DESC, a.id ASC
         LIMIT 20",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?)),
    )?;
    let mut top_tagged_map: HashMap<i64, i64> = HashMap::with_capacity(raw_top.len());
    if !raw_top.is_empty() {
        let ph = sql_placeholders(raw_top.len());
        let pvals: Vec<rusqlite::types::Value> = raw_top
            .iter()
            .map(|(id, ..)| rusqlite::types::Value::Integer(*id))
            .collect();
        for (aid, cnt) in query_vec(
            conn,
            &format!(
                "SELECT i.artist_id, COUNT(DISTINCT it.item_id) FROM item_tags it
                 JOIN items i ON i.id = it.item_id
                 WHERE i.missing = 0 AND i.artist_id IN ({ph}) GROUP BY i.artist_id"
            ),
            rusqlite::params_from_iter(pvals.iter()),
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )? {
            top_tagged_map.insert(aid, cnt);
        }
    }
    let top_artists = raw_top
        .into_iter()
        .map(|(artist_id, name, item_count, total_bytes, latest_date)| {
            let tagged_count = top_tagged_map.get(&artist_id).copied().unwrap_or(0);
            TopArtistInsight {
                artist_id,
                name,
                item_count,
                total_bytes,
                tagged_count,
                untagged_count: (item_count - tagged_count).max(0),
                tagged_pct: round_pct(tagged_count, item_count),
                latest_date,
            }
        })
        .collect();

    let map_bucket = |row: &rusqlite::Row<'_>| -> rusqlite::Result<DistributionBucket> {
        let count: i64 = row.get(1)?;
        Ok(DistributionBucket {
            key: row.get(0)?,
            count,
            total_bytes: row.get(2)?,
            pct: round_pct(count, total_items),
        })
    };
    let media_type_distribution = query_vec(
        conn,
        "SELECT CASE WHEN is_archive = 1 THEN 'archive' ELSE COALESCE(NULLIF(media_type, ''), 'other') END AS mt,
                COUNT(*) AS cnt, COALESCE(SUM(file_size), 0) AS bytes
         FROM items WHERE missing = 0 GROUP BY mt ORDER BY cnt DESC, bytes DESC",
        [],
        map_bucket,
    )?;
    let extension_distribution = query_vec(
        conn,
        "SELECT CASE
             WHEN LENGTH(file_name) > 3 AND SUBSTR(file_name, -3, 1) = '.' THEN LOWER(SUBSTR(file_name, -2))
             WHEN LENGTH(file_name) > 4 AND SUBSTR(file_name, -4, 1) = '.' THEN LOWER(SUBSTR(file_name, -3))
             WHEN LENGTH(file_name) > 5 AND SUBSTR(file_name, -5, 1) = '.' THEN LOWER(SUBSTR(file_name, -4))
             WHEN LENGTH(file_name) > 6 AND SUBSTR(file_name, -6, 1) = '.' THEN LOWER(SUBSTR(file_name, -5))
             WHEN LENGTH(file_name) > 7 AND SUBSTR(file_name, -7, 1) = '.' THEN LOWER(SUBSTR(file_name, -6))
             WHEN LENGTH(file_name) > 8 AND SUBSTR(file_name, -8, 1) = '.' THEN LOWER(SUBSTR(file_name, -7))
             ELSE '(none)' END AS ext,
             COUNT(*) AS cnt, COALESCE(SUM(file_size), 0) AS bytes
         FROM items WHERE missing = 0 GROUP BY ext ORDER BY cnt DESC, bytes DESC LIMIT 24",
        [],
        map_bucket,
    )?;
    let year_distribution = query_vec(
        conn,
        "SELECT CASE WHEN LENGTH(date) >= 4 AND SUBSTR(date, 1, 4) GLOB '[12][0-9][0-9][0-9]'
                     THEN SUBSTR(date, 1, 4) ELSE 'undated' END AS yr,
                COUNT(*) AS cnt, COALESCE(SUM(file_size), 0) AS bytes
         FROM items WHERE missing = 0 GROUP BY yr
         ORDER BY CASE WHEN yr = 'undated' THEN 1 ELSE 0 END ASC, yr ASC",
        [],
        |r| {
            Ok(YearTimelineBucket {
                year: r.get(0)?,
                count: r.get(1)?,
                total_bytes: r.get(2)?,
            })
        },
    )?;

    let db_file = main_db_file_from_connection(conn);
    let storage = compute_storage_breakdown(
        data_dir,
        cache_dir,
        db_file.as_deref(),
        total_media_bytes.max(0) as u64,
    );
    Ok(LibraryOverviewStats {
        summary: LibrarySummaryTotals {
            total_artists,
            active_artists,
            missing_artists,
            total_items,
            missing_items,
            total_media_bytes,
            tagged_items,
            untagged_items: (total_items - tagged_items).max(0),
            dated_items,
            undated_items: (total_items - dated_items).max(0),
            archived_items,
            favorite_items,
            hashed_items,
            dimensioned_items,
        },
        completeness: LibraryCompleteness {
            tagged_pct: round_pct(tagged_items, total_items),
            dated_pct: round_pct(dated_items, total_items),
            archived_pct: round_pct(archived_items, total_items),
            hashed_pct: round_pct(hashed_items, total_items),
            dimensions_pct: round_pct(dimensioned_items, total_items),
        },
        top_artists,
        media_type_distribution,
        extension_distribution,
        year_distribution,
        storage,
        generated_at: utc_now_iso(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistCoverEntry {
    pub artist_id: i64,
    pub name: String,
    pub search_text: String,
    pub cover_item_id: Option<i64>,
    pub cover_is_custom: bool,
    pub cover_url: Option<String>,
    pub item_count: i64,
    pub total_bytes: i64,
    pub latest_date: String,
    pub tagged_count: i64,
    pub untagged_count: i64,
}

fn cover_preview_url(item_id: Option<i64>) -> Option<String> {
    item_id.map(|id| format!("/api/file/preview?item_id={id}&max=480"))
}

pub fn list_artist_covers(conn: &Connection) -> Result<Vec<ArtistCoverEntry>> {
    let sfw_settings = load_sfw_settings(conn).unwrap_or_default();
    let sfw_clause = sfw_settings
        .enabled
        .then(|| sfw_item_allowed_sql_for_conn(conn, "i", &sfw_settings));
    let sfw_and = sfw_clause
        .as_ref()
        .map(|(c, _)| format!(" AND {c}"))
        .unwrap_or_default();
    let sfw_params: &[rusqlite::types::Value] = sfw_clause
        .as_ref()
        .map(|(_, p)| p.as_slice())
        .unwrap_or(&[]);

    let mut artists = query_vec(
        conn,
        "SELECT id, name FROM artists WHERE missing = 0",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?;
    artists.sort_by(|a, b| natural_compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
    if artists.is_empty() {
        return Ok(Vec::new());
    }

    let mut agg_map: HashMap<i64, (i64, i64, String)> = query_vec(
        conn,
        "SELECT artist_id, COUNT(*), COALESCE(SUM(file_size), 0),
                COALESCE(MAX(CASE WHEN date != '' AND SUBSTR(date, 1, 4) != '0000' THEN date ELSE '' END), '')
         FROM items WHERE missing = 0 GROUP BY artist_id",
        [],
        |r| Ok((r.get::<_, i64>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))),
    )?
    .into_iter()
    .collect();

    let tagged_map: HashMap<i64, i64> = query_vec(
        conn,
        "SELECT i.artist_id, COUNT(DISTINCT it.item_id) FROM item_tags it
         JOIN items i ON i.id = it.item_id WHERE i.missing = 0 GROUP BY i.artist_id",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?
    .into_iter()
    .collect();

    let custom_covers: HashMap<i64, i64> = if table_exists(conn, "artist_covers") {
        query_vec(
            conn,
            &format!(
                "SELECT c.artist_id, c.item_id FROM artist_covers c
                 JOIN items i ON i.id = c.item_id
                 WHERE i.artist_id = c.artist_id AND i.missing = 0{sfw_and}"
            ),
            rusqlite::params_from_iter(sfw_params.iter()),
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?
        .into_iter()
        .collect()
    } else {
        HashMap::new()
    };

    let mut fav_covers: HashMap<i64, i64> = HashMap::new();
    if table_exists(conn, "item_favorites") {
        for (aid, iid) in query_vec(
            conn,
            &format!(
                "SELECT i.artist_id, i.id FROM item_favorites f
                 JOIN items i ON i.id = f.item_id
                 WHERE i.missing = 0 AND i.media_type = 'image' AND i.is_archive = 0{sfw_and}
                 ORDER BY i.artist_id ASC, i.date DESC, i.id DESC"
            ),
            rusqlite::params_from_iter(sfw_params.iter()),
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )? {
            fav_covers.entry(aid).or_insert(iid);
        }
    }

    let mut latest_img_stmt = conn.prepare(&format!(
        "SELECT i.id FROM items i
         WHERE i.artist_id = ? AND i.missing = 0 AND i.media_type = 'image' AND i.is_archive = 0{sfw_and}
         ORDER BY i.date DESC, i.id DESC LIMIT 1"
    ))?;
    let mut latest_any_stmt = conn.prepare(&format!(
        "SELECT i.id FROM items i WHERE i.artist_id = ? AND i.missing = 0{sfw_and}
         ORDER BY i.date DESC, i.id DESC LIMIT 1"
    ))?;

    let mut results = Vec::with_capacity(artists.len());
    for (artist_id, name) in artists {
        let (item_count, total_bytes, latest_date) =
            agg_map.remove(&artist_id).unwrap_or((0, 0, String::new()));
        let tagged_count = tagged_map.get(&artist_id).copied().unwrap_or(0);
        let (cover_item_id, cover_is_custom) = if let Some(&cid) = custom_covers.get(&artist_id) {
            (Some(cid), true)
        } else if let Some(&fid) = fav_covers.get(&artist_id) {
            (Some(fid), false)
        } else if item_count > 0 {
            let mut p = Vec::with_capacity(1 + sfw_params.len());
            p.push(rusqlite::types::Value::Integer(artist_id));
            p.extend(sfw_params.iter().cloned());
            let found = latest_img_stmt
                .query_row(rusqlite::params_from_iter(p.iter()), |r| r.get(0))
                .optional()?
                .or(latest_any_stmt
                    .query_row(rusqlite::params_from_iter(p.iter()), |r| r.get(0))
                    .optional()?);
            (found, false)
        } else {
            (None, false)
        };
        let search_text = search_text_for_values(&[name.as_str()]);
        results.push(ArtistCoverEntry {
            artist_id,
            name,
            search_text,
            cover_url: cover_preview_url(cover_item_id),
            cover_item_id,
            cover_is_custom,
            item_count,
            total_bytes,
            latest_date,
            tagged_count,
            untagged_count: (item_count - tagged_count).max(0),
        });
    }
    Ok(results)
}

pub fn set_artist_cover(
    conn: &Connection,
    artist_id: i64,
    item_id: Option<i64>,
) -> Result<ArtistCoverEntry> {
    if artist_id <= 0 {
        return Err(anyhow!(OpsClientError::bad_request(
            "artist_id must be positive"
        )));
    }
    ensure_ops_analytics_tables(conn)?;
    let artist_exists: bool = query_scalar(
        conn,
        "SELECT EXISTS(SELECT 1 FROM artists WHERE id = ?1 AND missing = 0)",
        params![artist_id],
    )?;
    if !artist_exists {
        return Err(anyhow!(OpsClientError::not_found("artist not found")));
    }

    match item_id {
        None => {
            conn.execute(
                "DELETE FROM artist_covers WHERE artist_id = ?1",
                params![artist_id],
            )?;
        }
        Some(id) => {
            if id <= 0 {
                return Err(anyhow!(OpsClientError::bad_request(
                    "item_id must be positive (or null to clear cover)"
                )));
            }
            let item_row: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT artist_id, missing FROM items WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            match item_row {
                None => return Err(anyhow!(OpsClientError::not_found("item not found"))),
                Some((owner, _)) if owner != artist_id => {
                    return Err(anyhow!(OpsClientError::bad_request(
                        "item does not belong to the specified artist"
                    )));
                }
                Some((_, missing)) if missing != 0 => {
                    return Err(anyhow!(OpsClientError::bad_request(
                        "cannot set a missing item as artist cover"
                    )));
                }
                Some(_) => {}
            }
            conn.execute(
                "INSERT INTO artist_covers (artist_id, item_id, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(artist_id) DO UPDATE SET item_id = excluded.item_id, updated_at = excluded.updated_at",
                params![artist_id, id, utc_now_iso()],
            )?;
        }
    }

    list_artist_covers(conn)?
        .into_iter()
        .find(|entry| entry.artist_id == artist_id)
        .ok_or_else(|| anyhow!(OpsClientError::not_found("artist not found")))
}

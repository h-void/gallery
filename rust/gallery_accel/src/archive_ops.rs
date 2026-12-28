//! 7-Zip archive operations: inspection, single-entry streaming, safe extraction, and cold storage.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::media_serve::{
    blake3_file_key, cleanup_lru_dirs, env_non_empty, env_parse, env_parse_pos, has_ext_ci,
    is_single_volume_with_ext, now_unix_secs_f64, path_file_name_string, read_bounded_zip_file,
    resolve_cache_dir, run_cmd_bounded, touch_atime_file, try_enter_cache_gc, wait_flight_signal,
    write_file_atomic, BoundedCmdError, BoundedTtlCache, FlightTicket, InFlightMap, SlotGate,
    SlotGuard, TempPathGuard, ZipReadErr,
};
use crate::media_type::media_type_for_file;
use crate::model_config::{query_all, query_all_cached};

static CACHED_7Z_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
static SEVENZ_GATE: SlotGate = SlotGate::new();
static ARCHIVE_CACHE_GC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static ARCHIVE_CACHE_FLIGHTS: InFlightMap<String> = InFlightMap::new();

const SEVENZ_SLOT_WAIT: Duration = Duration::from_secs(30);
const SEVENZ_INSPECT_TIMEOUT: Duration = Duration::from_secs(60);
const SEVENZ_VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
const SEVENZ_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
const SEVENZ_EXTRACT_TIMEOUT: Duration = Duration::from_secs(600);
const SEVENZ_COMPRESS_TIMEOUT: Duration = Duration::from_secs(600);
const SEVENZ_COMPRESS_VERIFY_TIMEOUT: Duration = Duration::from_secs(300);
const SEVENZ_INSPECT_MAX_STDOUT_BYTES: u64 = 64 * 1024 * 1024;
const SEVENZ_VERIFY_MAX_STDOUT_BYTES: u64 = 4 * 1024 * 1024;
const SEVENZ_EXTRACT_MAX_STDOUT_BYTES: u64 = 4 * 1024 * 1024;
const SEVENZ_MAX_STDERR_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_MAX_EXTRACT_UNCOMPRESSED_BYTES: u64 = 20 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_PREVIEW_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_ARCHIVE_ENTRY_CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
const DEFAULT_SOLID_UNPACK_MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_SOLID_UNPACK_MAX_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const SOLID_UNPACK_MAX_ENTRIES: usize = 4096;
const ARCHIVE_ENTRY_CACHE_VERSION: &[u8] = b"archive-entry-cache-v1";
const ARCHIVE_ENTRY_MAX_EDGE_MIN: u32 = 64;
const ARCHIVE_ENTRY_MAX_EDGE_MAX: u32 = 4096;
const SEVENZ_AES_METHOD_ID: [u8; 4] = [0x06, 0xF1, 0x07, 0x01];

fn sevenz_max_concurrency() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_parse_pos("ARCHIVE_7Z_MAX_CONCURRENCY", 4))
}

struct SevenZSlotGuard(#[allow(dead_code)] SlotGuard);

impl SevenZSlotGuard {
    fn acquire_blocking() -> Result<Self> {
        SEVENZ_GATE
            .acquire(sevenz_max_concurrency(), SEVENZ_SLOT_WAIT)
            .map(Self)
            .ok_or_else(|| anyhow!("7-Zip concurrency slot busy for over {SEVENZ_SLOT_WAIT:?}"))
    }
}

fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: u64,
    max_stderr_bytes: u64,
    label: &str,
) -> Result<Output> {
    run_cmd_bounded(cmd, timeout, max_stdout_bytes, max_stderr_bytes, false)
        .map_err(|e| e.into_anyhow(label, Some(timeout)))
}

fn build_7z_cmd(bin: &Path, subcmd: &str, flags: &[&str], password: Option<&str>) -> Command {
    let mut cmd = Command::new(bin);
    cmd.arg(subcmd).args(flags).args(["-bsp0", "-bd"]);
    if let Some(pwd) = password.filter(|p| !p.is_empty()) {
        cmd.arg(format!("-p{pwd}"));
    } else {
        cmd.arg("-p");
    }
    cmd
}

fn is_7z_password_error(stderr: &str) -> bool {
    stderr.contains("Wrong password")
        || stderr.contains("Cannot open encrypted archive")
        || stderr.contains("Enter password")
        || stderr.contains("Data Error in encrypted file")
}

fn is_7z_missing_volume_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("missing volume")
        || lower.contains("unavailable data")
        || lower.contains("unexpected end of archive")
}

pub fn find_7z_binary() -> Result<PathBuf> {
    CACHED_7Z_BIN
        .get_or_init(resolve_7z_binary_path)
        .clone()
        .ok_or_else(|| anyhow!("7-Zip executable (7zz / 7z) not found"))
}

fn resolve_7z_binary_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_path) = std::env::var("GALLERY_7Z_PATH") {
        candidates.push(PathBuf::from(env_path));
    }
    if let Some(parent) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        candidates.push(parent.join(if cfg!(windows) { "7z.exe" } else { "7zz" }));
    }
    #[cfg(windows)]
    candidates.extend(
        [
            r"C:\Program Files\7-Zip\7z.exe",
            r"C:\Program Files (x86)\7-Zip\7z.exe",
            r"C:\Program Files\PeaZip\res\bin\7z\7z.exe",
            r"C:\Program Files (x86)\PeaZip\res\bin\7z\7z.exe",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    let rels: &[&str] = if cfg!(windows) {
        &[
            ".test-cache/tools/7zip-win/7z.exe",
            "app/bin/7z.exe",
            "output/rust/7zip-win/7z.exe",
        ]
    } else {
        &["app/bin/7zz", "output/rust/7zz", "bin/7zz"]
    };
    if let Ok(cur) = std::env::current_dir() {
        for base in cur.ancestors().take(3) {
            candidates.extend(rels.iter().map(|r| base.join(r)));
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["7z.exe", "7z", "7za.exe", "7zz.exe"]
    } else {
        &["7zz", "7z", "7za"]
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.extend(names.iter().map(|n| dir.join(n)));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveInspectResponse {
    pub archive_name: String,
    pub archive_size: u64,
    pub is_encrypted: bool,
    pub header_encrypted: bool,
    pub stats: ArchiveStats,
    pub entries: Vec<ArchiveEntryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_password: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_passwords: Vec<String>,
    #[serde(skip)]
    unsafe_entries: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveStats {
    pub total_files: usize,
    pub images: usize,
    pub videos: usize,
    pub sources: usize,
    pub texts: usize,
    pub others: usize,
    pub total_uncompressed_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntryItem {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub packed_size: u64,
    pub modified: String,
    pub encrypted: bool,
    pub media_type: Option<String>,
}

pub fn inspect_archive(
    archive_path: &Path,
    password: Option<&str>,
) -> Result<ArchiveInspectResponse> {
    let bin = find_7z_binary()?;
    inspect_archive_with_bin(&bin, archive_path, password, SEVENZ_INSPECT_TIMEOUT)
}

fn validate_archive_entry_path(raw_path: &str) -> std::result::Result<(), &'static str> {
    if raw_path.is_empty() {
        return Err("empty entry path");
    }
    if raw_path.contains('\0') {
        return Err("NUL byte in entry path");
    }
    if raw_path.starts_with('/') || raw_path.starts_with('\\') {
        return Err("absolute or UNC path");
    }
    let mut first_meaningful = None;
    for seg in raw_path.split(['/', '\\']) {
        if seg == ".." {
            return Err("parent directory traversal");
        }
        if !seg.is_empty() && seg != "." && first_meaningful.is_none() {
            first_meaningful = Some(seg);
        }
    }
    if let Some(first) = first_meaningful {
        let b = first.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return Err("Windows drive-letter path");
        }
    }
    let normalized = raw_path.replace('\\', "/");
    for candidate in [raw_path, normalized.as_str()] {
        for comp in Path::new(candidate).components() {
            match comp {
                std::path::Component::ParentDir => return Err("parent directory traversal"),
                std::path::Component::RootDir => return Err("absolute path"),
                std::path::Component::Prefix(_) => return Err("path prefix"),
                _ => {}
            }
        }
    }
    Ok(())
}

fn is_posix_mode_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 10
        && matches!(b[0], b'-' | b'd' | b'l' | b'c' | b'b' | b'p' | b's')
        && b[1..]
            .iter()
            .all(|c| matches!(c, b'r' | b'w' | b'x' | b's' | b'S' | b't' | b'T' | b'-'))
}

fn posix_link_reason(token: &str, suffix: &str) -> Option<&'static str> {
    match (token.as_bytes()[0], suffix) {
        (b'l', "attr") => Some("symlink attribute"),
        (b'c' | b'b' | b'p' | b's', "attr") => Some("special file attribute"),
        (b'l', "mode") => Some("symlink mode"),
        (b'c' | b'b' | b'p' | b's', "mode") => Some("special file mode"),
        _ => None,
    }
}

fn attributes_indicate_link_or_special(val: &str) -> Option<&'static str> {
    for token in val.split_whitespace() {
        if is_posix_mode_token(token) {
            if let Some(r) = posix_link_reason(token, "attr") {
                return Some(r);
            }
        } else if token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'.' || b == b'_')
            && token.as_bytes().contains(&b'L')
        {
            return Some("reparse point / symlink attribute");
        }
    }
    None
}

fn mode_indicates_link_or_special(val: &str) -> Option<&'static str> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_posix_mode_token(trimmed) {
        return posix_link_reason(trimmed, "mode");
    }
    let octal = trimmed.strip_prefix("0o").unwrap_or(trimmed);
    if !octal.is_empty() && octal.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        if let Ok(mode) = u32::from_str_radix(octal, 8) {
            return match mode & 0o170000 {
                0o120000 => Some("symlink mode"),
                0o020000 | 0o060000 | 0o010000 | 0o140000 => Some("special file mode"),
                _ => None,
            };
        }
    }
    None
}

fn is_archive_junk_path(path: &str) -> bool {
    path.starts_with("__MACOSX/")
        || path == "__MACOSX"
        || path.ends_with(".DS_Store")
        || path.ends_with("Thumbs.db")
        || path.ends_with("desktop.ini")
}

fn parse_7z_slt_output(
    stdout_str: &str,
    archive_name: String,
    archive_path: &Path,
    archive_size: u64,
    password_error: bool,
) -> ArchiveInspectResponse {
    let mut entries = Vec::new();
    let mut unsafe_entries = Vec::new();
    let mut stats = ArchiveStats::default();
    let mut any_encrypted = false;

    let norm_arch_name = archive_name.to_ascii_lowercase();
    let norm_arch_path = archive_path.to_string_lossy().replace('\\', "/");
    let norm_stdout = stdout_str.replace("\r\n", "\n");

    for block in norm_stdout
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        let (mut raw_path, mut path, mut modified) = (String::new(), String::new(), String::new());
        let (mut is_dir, mut encrypted, mut is_header_blk, mut has_entry) =
            (false, false, false, false);
        let (mut size, mut packed_size) = (0u64, 0u64);
        let mut unsafe_reason: Option<&'static str> = None;

        for (key, val) in block
            .lines()
            .filter_map(|l| l.trim().split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()))
        {
            match key {
                "Path" => {
                    raw_path = val.to_string();
                    path = val.replace('\\', "/");
                }
                "Folder" => {
                    is_dir = val == "+";
                    has_entry = true;
                }
                "Size" => size = val.parse().unwrap_or(0),
                "Packed Size" => packed_size = val.parse().unwrap_or(0),
                "Modified" => modified = val.to_string(),
                "Encrypted" => encrypted = val == "+",
                "Attributes" => {
                    has_entry = true;
                    if val.starts_with('D')
                        || val
                            .split_whitespace()
                            .any(|t| is_posix_mode_token(t) && t.starts_with('d'))
                    {
                        is_dir = true;
                    }
                    unsafe_reason =
                        unsafe_reason.or_else(|| attributes_indicate_link_or_special(val));
                }
                "Mode" => {
                    has_entry = true;
                    unsafe_reason = unsafe_reason.or_else(|| mode_indicates_link_or_special(val));
                }
                "Symbolic Link" | "Hard Link" | "Link" if !val.is_empty() => {
                    has_entry = true;
                    unsafe_reason = Some(match key {
                        "Symbolic Link" => "symbolic link",
                        "Hard Link" => "hard link",
                        _ => "link",
                    });
                }
                "Anti" if val == "+" => {
                    has_entry = true;
                    unsafe_reason = Some("anti-item");
                }
                "Type" | "Physical Size" => is_header_blk = true,
                _ => {}
            }
        }
        if path.is_empty() {
            continue;
        }
        if unsafe_reason.is_none()
            && !has_entry
            && (is_header_blk
                || (path.eq_ignore_ascii_case(&norm_arch_path) && size == archive_size))
            && path.len() >= norm_arch_name.len()
            && path.as_bytes()[path.len() - norm_arch_name.len()..]
                .eq_ignore_ascii_case(norm_arch_name.as_bytes())
        {
            continue;
        }
        if let Err(reason) = validate_archive_entry_path(&raw_path) {
            unsafe_entries.push(format!("{raw_path}: {reason}"));
        } else if let Some(reason) = unsafe_reason {
            unsafe_entries.push(format!("{raw_path}: {reason}"));
        }
        if is_archive_junk_path(&path) {
            continue;
        }
        if path.ends_with('/') {
            is_dir = true;
        }
        any_encrypted |= encrypted;
        let fname = path.rsplit('/').next().unwrap_or(&path);
        let mtype = (!is_dir)
            .then(|| media_type_for_file(fname).map(str::to_string))
            .flatten();
        if !is_dir {
            stats.total_files += 1;
            stats.total_uncompressed_bytes += size;
            match mtype.as_deref() {
                Some("image") => stats.images += 1,
                Some("video") => stats.videos += 1,
                Some("source") => stats.sources += 1,
                Some("text") => stats.texts += 1,
                _ => stats.others += 1,
            }
        }
        entries.push(ArchiveEntryItem {
            path,
            is_dir,
            size,
            packed_size,
            modified,
            encrypted,
            media_type: mtype,
        });
    }

    ArchiveInspectResponse {
        archive_name,
        archive_size,
        is_encrypted: any_encrypted || password_error,
        header_encrypted: false,
        stats,
        entries,
        matched_password: None,
        candidate_passwords: Vec::new(),
        unsafe_entries,
    }
}

fn inspect_archive_with_bin(
    bin: &Path,
    archive_path: &Path,
    password: Option<&str>,
    timeout: Duration,
) -> Result<ArchiveInspectResponse> {
    let archive_size = std::fs::metadata(archive_path)
        .with_context(|| format!("stat archive: {}", archive_path.display()))?
        .len();
    let archive_name = match path_file_name_string(archive_path) {
        s if !s.is_empty() => s,
        _ => "archive".to_string(),
    };

    let mut cmd = build_7z_cmd(bin, "l", &["-slt", "-ba"], password);
    cmd.arg("--").arg(archive_path);
    let output = run_7z_slotted(
        &mut cmd,
        timeout,
        SEVENZ_INSPECT_MAX_STDOUT_BYTES,
        "7z inspect command",
    )?;
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    let password_error = stderr_str.contains("Wrong password")
        || stderr_str.contains("Cannot open encrypted archive")
        || stderr_str.contains("Enter password");
    if !output.status.success() {
        if password_error {
            return Ok(ArchiveInspectResponse {
                archive_name,
                archive_size,
                is_encrypted: true,
                header_encrypted: true,
                stats: ArchiveStats::default(),
                entries: Vec::new(),
                matched_password: None,
                candidate_passwords: Vec::new(),
                unsafe_entries: Vec::new(),
            });
        }
        bail!("7-Zip inspection failed: {stderr_str}");
    }
    Ok(parse_7z_slt_output(
        &stdout_str,
        archive_name,
        archive_path,
        archive_size,
        password_error,
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistArchivePasswordRow {
    pub password: String,
    pub hit_count: i64,
    pub last_used_at: f64,
}

pub fn ensure_archive_password_schema(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS artist_archive_passwords (
            artist_id INTEGER NOT NULL,
            password TEXT NOT NULL,
            hit_count INTEGER NOT NULL DEFAULT 1,
            last_used_at REAL NOT NULL,
            PRIMARY KEY (artist_id, password)
        );
        CREATE INDEX IF NOT EXISTS idx_artist_archive_passwords_rank
            ON artist_archive_passwords(artist_id, hit_count DESC, last_used_at DESC);",
    )?;
    Ok(())
}

fn map_pwd_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArtistArchivePasswordRow> {
    Ok(ArtistArchivePasswordRow {
        password: r.get(0)?,
        hit_count: r.get(1)?,
        last_used_at: r.get(2)?,
    })
}

fn run_7z_slotted(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: u64,
    label: &str,
) -> Result<Output> {
    let _slot = SevenZSlotGuard::acquire_blocking()?;
    run_command_output_with_timeout(cmd, timeout, max_stdout, SEVENZ_MAX_STDERR_BYTES, label)
}

fn upsert_artist_password_sql(
    conn: &rusqlite::Connection,
    artist_id: i64,
    pwd: &str,
    initial_hits: i64,
    on_conflict: &str,
) -> Result<usize> {
    ensure_archive_password_schema(conn)?;
    let sql = format!(
        "INSERT INTO artist_archive_passwords (artist_id, password, hit_count, last_used_at)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(artist_id, password) {on_conflict}"
    );
    Ok(conn.execute(
        &sql,
        rusqlite::params![artist_id, pwd, initial_hits, now_unix_secs_f64()],
    )?)
}

pub fn record_artist_archive_password(conn: &rusqlite::Connection, artist_id: i64, password: &str) {
    let pwd = password.trim();
    if artist_id > 0 && !pwd.is_empty() && pwd.len() <= 128 {
        let _ = upsert_artist_password_sql(
            conn,
            artist_id,
            pwd,
            1,
            "DO UPDATE SET hit_count = hit_count + 1, last_used_at = excluded.last_used_at",
        );
    }
}

pub fn seed_artist_archive_password(
    conn: &rusqlite::Connection,
    artist_id: i64,
    password: &str,
) -> bool {
    let pwd = password.trim();
    artist_id > 0
        && !pwd.is_empty()
        && pwd.len() <= 128
        && upsert_artist_password_sql(conn, artist_id, pwd, 0, "DO NOTHING")
            .is_ok_and(|changed| changed > 0)
}

pub fn upsert_artist_archive_password_manual(
    conn: &rusqlite::Connection,
    artist_id: i64,
    password: &str,
) -> Result<ArtistArchivePasswordRow> {
    let pwd = password.trim();
    if artist_id <= 0 {
        bail!("invalid artist_id");
    }
    if pwd.is_empty() || pwd.len() > 128 {
        bail!("密码不能为空且长度不超过 128 字符");
    }
    upsert_artist_password_sql(
        conn,
        artist_id,
        pwd,
        1,
        "DO UPDATE SET hit_count = MAX(artist_archive_passwords.hit_count, 1), last_used_at = excluded.last_used_at",
    )?;
    Ok(conn.query_row(
        "SELECT password, hit_count, last_used_at FROM artist_archive_passwords
         WHERE artist_id = ?1 AND password = ?2",
        rusqlite::params![artist_id, pwd],
        map_pwd_row,
    )?)
}

pub fn delete_artist_archive_password(
    conn: &rusqlite::Connection,
    artist_id: i64,
    password: &str,
) -> Result<bool> {
    let pwd = password.trim();
    if artist_id <= 0 || pwd.is_empty() {
        return Ok(false);
    }
    ensure_archive_password_schema(conn)?;
    Ok(conn.execute(
        "DELETE FROM artist_archive_passwords WHERE artist_id = ?1 AND password = ?2",
        rusqlite::params![artist_id, pwd],
    )? > 0)
}

pub fn list_artist_archive_passwords(
    conn: &rusqlite::Connection,
    artist_id: i64,
) -> Result<Vec<ArtistArchivePasswordRow>> {
    if artist_id <= 0 || !crate::sfw_filter::table_exists(conn, "artist_archive_passwords") {
        return Ok(Vec::new());
    }
    Ok(query_all_cached(
        conn,
        "SELECT password, hit_count, last_used_at FROM artist_archive_passwords
         WHERE artist_id = ?1 ORDER BY hit_count DESC, last_used_at DESC LIMIT 50",
        [artist_id],
        map_pwd_row,
    )?)
}

pub fn lookup_artist_id_for_archive(
    conn: &rusqlite::Connection,
    archive_path: &Path,
) -> Option<i64> {
    let raw = archive_path.to_string_lossy().into_owned();
    let norm = raw.replace('\\', "/");
    if let Ok(Some(aid)) = conn.query_row(
        "SELECT artist_id FROM items WHERE file_path IN (?1, ?2) LIMIT 1",
        rusqlite::params![raw, norm],
        |r| r.get::<_, Option<i64>>(0),
    ) {
        return Some(aid);
    }
    conn.query_row(
        "SELECT id FROM artists
         WHERE COALESCE(missing, 0) = 0
           AND (replace(path, '\\', '/') = ?1
             OR substr(?1, 1, length(replace(path, '\\', '/')) + 1) = replace(path, '\\', '/') || '/')
         ORDER BY length(path) DESC LIMIT 1",
        [&norm],
        |r| r.get::<_, i64>(0),
    )
    .ok()
}

fn is_plain_password_token(line: &str) -> Option<&str> {
    let clean = line.trim_start_matches('\u{feff}').trim();
    (!clean.is_empty()
        && clean.len() <= 64
        && !clean.contains(char::is_whitespace)
        && !clean.starts_with("http://")
        && !clean.starts_with("https://"))
    .then_some(clean)
}

fn query_artist_strings(conn: &rusqlite::Connection, sql: &str, artist_id: i64) -> Vec<String> {
    query_all(conn, sql, [artist_id], |r| r.get::<_, String>(0)).unwrap_or_default()
}

pub fn collect_candidate_passwords(
    conn: Option<&rusqlite::Connection>,
    artist_id: Option<i64>,
    archive_path: &Path,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |cand: &str| {
        let trimmed = cand
            .trim()
            .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”'));
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && out.len() < 16
            && !out.iter().any(|e| e == trimmed)
        {
            out.push(trimmed.to_string());
        }
    };

    static LABELED_PWD_RE: OnceLock<regex::Regex> = OnceLock::new();
    let labeled_re = LABELED_PWD_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:解压密码|解压码|密码|提取码|password|passcode|pass|pwd|pw)\s*(?:[:：=\-]|is|为)?\s*([^\s\r\n,，。；;！!]{1,64})",
        )
        .unwrap()
    });

    if let Some(read_dir) = archive_path
        .parent()
        .and_then(|p| std::fs::read_dir(p).ok())
    {
        let mut txt_files: Vec<PathBuf> = read_dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && has_ext_ci(p, &["txt"]))
            .take(16)
            .collect();
        txt_files.sort();
        for txt_path in txt_files {
            let Ok(mut f) = std::fs::File::open(&txt_path) else {
                continue;
            };
            let mut buf = Vec::with_capacity(4096);
            if f.by_ref().take(16_384).read_to_end(&mut buf).is_err() {
                continue;
            }
            let content = String::from_utf8_lossy(&buf);
            let mut matched = false;
            for caps in labeled_re.captures_iter(&content) {
                if let Some(m) = caps.get(1) {
                    push_unique(m.as_str());
                    matched = true;
                }
            }
            let lines: Vec<&str> = content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let fname_lower = txt_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_pwd_named = ["密码", "pass", "pwd", "pw"]
                .iter()
                .any(|k| fname_lower.contains(k));
            let take_n = if lines.len() == 1 {
                1
            } else if !matched && is_pwd_named {
                4
            } else {
                0
            };
            for line in lines.into_iter().take(take_n) {
                if let Some(tok) = is_plain_password_token(line) {
                    push_unique(tok);
                }
            }
        }
    }

    if let (Some(c), Some(aid)) = (conn, artist_id) {
        for sql in [
            "SELECT password FROM artist_archive_passwords WHERE artist_id = ?1 ORDER BY hit_count DESC, last_used_at DESC LIMIT 12",
            "SELECT passcode FROM artist_link_occurrences WHERE artist_id = ?1 AND passcode != '' ORDER BY id DESC LIMIT 8",
        ] {
            for s in query_artist_strings(c, sql, aid) {
                push_unique(&s);
            }
        }
        for content in query_artist_strings(
            c,
            "SELECT kp.content FROM kemono_posts kp JOIN kemono_subscriptions ks ON ks.id = kp.subscription_id
             WHERE ks.artist_id = ?1 AND kp.content IS NOT NULL AND kp.content != '' ORDER BY kp.id DESC LIMIT 30",
            aid,
        ) {
            for pwd in crate::pawchive::extract_archive_passwords(&content) {
                push_unique(&pwd);
            }
        }
    }
    out
}

fn verify_archive_password_entry_with_bin(
    bin: &Path,
    archive_path: &Path,
    entries: &[ArchiveEntryItem],
    password: &str,
    timeout: Duration,
) -> bool {
    if password.is_empty() {
        return false;
    }
    let pick = |only_encrypted: bool| {
        entries
            .iter()
            .filter(|e| !e.is_dir && e.size <= 64 * 1024 * 1024 && (!only_encrypted || e.encrypted))
            .min_by_key(|e| e.packed_size.max(e.size))
    };
    let mut cmd = build_7z_cmd(bin, "t", &[], Some(password));
    cmd.arg("--").arg(archive_path);
    if let Some(entry) = pick(true).or_else(|| pick(false)) {
        if !entry.path.starts_with('@') && !entry.path.contains(['*', '?']) {
            cmd.arg(&entry.path);
        }
    }
    run_7z_slotted(
        &mut cmd,
        timeout,
        SEVENZ_VERIFY_MAX_STDOUT_BYTES,
        "7z password verify command",
    )
    .is_ok_and(|out| out.status.success())
}

pub fn inspect_archive_with_candidates(
    archive_path: &Path,
    password: Option<&str>,
    candidates: &[String],
) -> Result<ArchiveInspectResponse> {
    let bin = find_7z_binary()?;
    inspect_archive_with_bin_and_candidates(
        &bin,
        archive_path,
        password,
        candidates,
        SEVENZ_INSPECT_TIMEOUT,
        SEVENZ_VERIFY_TIMEOUT,
    )
}

fn inspect_archive_with_bin_and_candidates(
    bin: &Path,
    archive_path: &Path,
    password: Option<&str>,
    candidates: &[String],
    inspect_timeout: Duration,
    verify_timeout: Duration,
) -> Result<ArchiveInspectResponse> {
    let explicit_pwd = password.map(str::trim).filter(|p| !p.is_empty());
    let mut res = inspect_archive_with_bin(bin, archive_path, explicit_pwd, inspect_timeout)?;
    res.candidate_passwords = candidates.to_vec();

    let verify = |entries: &[ArchiveEntryItem], pwd: &str| {
        verify_archive_password_entry_with_bin(bin, archive_path, entries, pwd, verify_timeout)
    };
    if let Some(pwd) = explicit_pwd {
        if !res.header_encrypted && (!res.is_encrypted || verify(&res.entries, pwd)) {
            res.matched_password = Some(pwd.to_string());
        }
        return Ok(res);
    }
    if !res.is_encrypted || candidates.is_empty() {
        return Ok(res);
    }
    for cand in candidates {
        if res.header_encrypted {
            if let Ok(mut trial) =
                inspect_archive_with_bin(bin, archive_path, Some(cand), inspect_timeout)
            {
                if !trial.header_encrypted
                    && (!trial.entries.iter().any(|e| e.encrypted) || verify(&trial.entries, cand))
                {
                    trial.matched_password = Some(cand.clone());
                    trial.candidate_passwords = candidates.to_vec();
                    return Ok(trial);
                }
            }
        } else if verify(&res.entries, cand) {
            res.matched_password = Some(cand.clone());
            break;
        }
    }
    Ok(res)
}

fn archive_entry_cache_max_bytes() -> u64 {
    env_parse(
        "ARCHIVE_ENTRY_CACHE_MAX_BYTES",
        DEFAULT_ARCHIVE_ENTRY_CACHE_MAX_BYTES,
    )
}

fn archive_entry_cache_root_path() -> Option<PathBuf> {
    if archive_entry_cache_max_bytes() == 0 {
        return None;
    }
    let data_dir = env_non_empty("DATA_DIR").unwrap_or_else(|| "data".to_string());
    resolve_cache_dir(
        "ARCHIVE_ENTRY_CACHE_DIR",
        Some("archive-entries"),
        Some(
            PathBuf::from(data_dir)
                .join("cache")
                .join("archive-entries"),
        ),
    )
}

fn sanitize_and_validate_entry_path(entry_path: &str) -> Result<String> {
    let clean = entry_path.replace('\\', "/");
    if clean.contains(['*', '?', '\0', ':'])
        || clean.is_empty()
        || clean.starts_with(['/', '@'])
        || validate_archive_entry_path(&clean).is_err()
    {
        bail!("invalid entry path");
    }
    Ok(clean)
}

fn is_zip_or_cbz_single_volume(archive_path: &Path) -> bool {
    is_single_volume_with_ext(archive_path, &["zip", "cbz"])
}

fn is_solid_cacheable_archive(archive_path: &Path) -> bool {
    archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            crate::media_type::is_7z_archive_filename(name)
                || crate::media_type::is_primary_split_archive(name)
                || crate::media_type::is_primary_part_archive(name)
                || has_ext_ci(archive_path, &["7z", "rar", "cbr"])
        })
}

enum ZipFastReadOutcome {
    Ok(Vec<u8>),
    NotFound,
    TooLarge,
    FallbackTo7z,
}

fn try_read_zip_entry_fast(archive_path: &Path, clean_entry: &str) -> ZipFastReadOutcome {
    let Ok(file) = std::fs::File::open(archive_path) else {
        return ZipFastReadOutcome::FallbackTo7z;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return ZipFastReadOutcome::FallbackTo7z;
    };
    let read_res = |res: zip::result::ZipResult<zip::read::ZipFile<'_, std::fs::File>>| match res {
        Ok(mut entry) => match read_bounded_zip_file(&mut entry, MAX_ARCHIVE_PREVIEW_BYTES) {
            Ok(buf) => ZipFastReadOutcome::Ok(buf),
            Err(ZipReadErr::IsDir) => ZipFastReadOutcome::NotFound,
            Err(ZipReadErr::TooLarge) => ZipFastReadOutcome::TooLarge,
            Err(ZipReadErr::Io) => ZipFastReadOutcome::FallbackTo7z,
        },
        Err(zip::result::ZipError::FileNotFound) => ZipFastReadOutcome::NotFound,
        Err(_) => ZipFastReadOutcome::FallbackTo7z,
    };
    let first = read_res(archive.by_name(clean_entry));
    if !matches!(first, ZipFastReadOutcome::NotFound) {
        return first;
    }
    let target = clean_entry.trim_start_matches("./");
    let matched_idx = (0..archive.len()).find(|&i| {
        archive
            .by_index_raw(i)
            .is_ok_and(|raw| raw.name().replace('\\', "/").trim_start_matches("./") == target)
    });
    match matched_idx {
        Some(idx) => read_res(archive.by_index(idx)),
        None => ZipFastReadOutcome::NotFound,
    }
}

fn archive_cache_key(archive_path: &Path, password: Option<&str>) -> Option<(String, u64)> {
    let canonical = crate::fs_util::safe_canonicalize(archive_path).ok()?;
    let mut suffix = Vec::with_capacity(33);
    if let Some(pwd) = password.filter(|p| !p.is_empty()) {
        suffix.push(1);
        suffix.extend_from_slice(blake3::hash(pwd.as_bytes()).as_bytes());
    } else {
        suffix.push(0);
    }
    let (key, size) = blake3_file_key(&canonical, ARCHIVE_ENTRY_CACHE_VERSION, &suffix)?;
    Some((key[..32].to_string(), size))
}

fn entry_cache_hash(clean_entry: &str) -> String {
    blake3::hash(clean_entry.trim_start_matches("./").as_bytes())
        .to_hex()
        .to_string()
}

fn maybe_cleanup_archive_entry_cache(root: &Path, max_bytes: u64, reserve_bytes: u64) {
    if max_bytes == 0 {
        return;
    }
    if let Some(_guard) = try_enter_cache_gc(&ARCHIVE_CACHE_GC_IN_FLIGHT, None) {
        let _ = cleanup_archive_entry_cache(root, max_bytes, reserve_bytes);
    }
}

pub(crate) fn cleanup_archive_entry_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    let now = SystemTime::now();
    cleanup_lru_dirs(root, max_bytes, reserve_bytes, |path| {
        std::fs::read_dir(path).ok().is_some_and(|iter| {
            iter.filter_map(Result::ok).any(|child| {
                child.file_name().to_string_lossy().starts_with(".staging-")
                    && child
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| now.duration_since(t).ok())
                        .is_some_and(|age| age < Duration::from_secs(600))
            })
        })
    })
}

fn try_populate_solid_archive_cache(
    bin: &Path,
    archive_path: &Path,
    password: Option<&str>,
    cache_root: &Path,
    archive_dir: &Path,
) -> bool {
    let solid_ready = archive_dir.join(".solid_ready");
    if solid_ready.is_file() {
        return true;
    }
    let max_uncompressed = env_parse_pos(
        "ARCHIVE_SOLID_CACHE_MAX_BYTES",
        DEFAULT_SOLID_UNPACK_MAX_UNCOMPRESSED_BYTES,
    );
    let max_cache = archive_entry_cache_max_bytes();
    let effective_limit = max_uncompressed.min(max_cache);
    if effective_limit == 0 {
        return false;
    }
    let Ok(inspect) = inspect_archive_with_bin(bin, archive_path, password, SEVENZ_INSPECT_TIMEOUT)
    else {
        return false;
    };
    if inspect.header_encrypted
        || !inspect.unsafe_entries.is_empty()
        || inspect.entries.is_empty()
        || inspect.entries.len() > SOLID_UNPACK_MAX_ENTRIES
        || inspect.stats.total_uncompressed_bytes == 0
        || inspect.stats.total_uncompressed_bytes > effective_limit
    {
        return false;
    }

    maybe_cleanup_archive_entry_cache(
        cache_root,
        max_cache,
        inspect.stats.total_uncompressed_bytes,
    );
    let staging = archive_dir.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&staging).is_err() {
        return false;
    }
    let _staging_guard = TempPathGuard::dir(staging.clone());

    let mut cmd = build_7z_cmd(bin, "x", &["-y", "-mmt=on", "-snl", "-snh"], password);
    cmd.arg(format!("-o{}", staging.display()))
        .arg("--")
        .arg(archive_path);
    let Ok(output) = run_7z_slotted(
        &mut cmd,
        SEVENZ_STREAM_TIMEOUT,
        SEVENZ_EXTRACT_MAX_STDOUT_BYTES,
        "7z solid cache unpack",
    ) else {
        return false;
    };
    if !matches!(output.status.code(), Some(0 | 1)) {
        return false;
    }

    let entries_dir = archive_dir.join("entries");
    if std::fs::create_dir_all(&entries_dir).is_err() {
        return false;
    }
    let (mut stored, mut stored_bytes) = (0usize, 0u64);
    for entry in walkdir::WalkDir::new(&staging)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
    {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_ARCHIVE_PREVIEW_BYTES {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&staging) else {
            continue;
        };
        let rel_norm = rel.to_string_lossy().replace('\\', "/");
        if validate_archive_entry_path(&rel_norm).is_err() {
            continue;
        }
        stored_bytes = stored_bytes.saturating_add(meta.len());
        if stored_bytes > effective_limit {
            return false;
        }
        let dest = entries_dir.join(format!("{}.bin", entry_cache_hash(&rel_norm)));
        if std::fs::rename(entry.path(), &dest).is_ok()
            || std::fs::copy(entry.path(), &dest).is_ok()
        {
            stored += 1;
        }
    }
    if stored == 0 {
        return false;
    }
    let _ = std::fs::write(&solid_ready, stored.to_string());
    touch_atime_file(archive_dir);
    maybe_cleanup_archive_entry_cache(cache_root, max_cache, 0);
    true
}

fn read_cached_archive_bytes(archive_dir: &Path, file: &Path, check_jpeg: bool) -> Option<Vec<u8>> {
    if !file.is_file() {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    let valid = if check_jpeg {
        crate::image_preview::looks_like_jpeg(&bytes)
    } else {
        bytes.len() as u64 <= MAX_ARCHIVE_PREVIEW_BYTES
    };
    valid.then(|| {
        touch_atime_file(archive_dir);
        bytes
    })
}

fn store_cached_archive_bytes(cache_root: &Path, archive_dir: &Path, dest: &Path, bytes: &[u8]) {
    maybe_cleanup_archive_entry_cache(
        cache_root,
        archive_entry_cache_max_bytes(),
        bytes.len() as u64,
    );
    if write_file_atomic(dest, bytes, false) {
        touch_atime_file(archive_dir);
    }
}

pub fn stream_archive_entry(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let clean_entry = sanitize_and_validate_entry_path(entry_path)?;
    let effective_pwd = password.filter(|p| !p.is_empty());

    if effective_pwd.is_none() && is_zip_or_cbz_single_volume(archive_path) {
        match try_read_zip_entry_fast(archive_path, &clean_entry) {
            ZipFastReadOutcome::Ok(bytes) => return Ok(bytes),
            ZipFastReadOutcome::TooLarge => bail!("entry exceeds 50MB in-memory preview limit"),
            ZipFastReadOutcome::NotFound => bail!("entry not found"),
            ZipFastReadOutcome::FallbackTo7z => {}
        }
    }

    let cache_ctx = archive_entry_cache_root_path().and_then(|root| {
        let (key, archive_size) = archive_cache_key(archive_path, effective_pwd)?;
        let archive_dir = root.join(&key);
        let entry_file = archive_dir
            .join("entries")
            .join(format!("{}.bin", entry_cache_hash(&clean_entry)));
        Some((root, key, archive_size, archive_dir, entry_file))
    });

    if let Some((_, _, _, ref archive_dir, ref entry_file)) = cache_ctx {
        if let Some(bytes) = read_cached_archive_bytes(archive_dir, entry_file, false) {
            return Ok(bytes);
        }
    }

    let bin = find_7z_binary()?;
    let max_solid_archive = env_parse_pos(
        "ARCHIVE_SOLID_CACHE_MAX_ARCHIVE_BYTES",
        DEFAULT_SOLID_UNPACK_MAX_ARCHIVE_BYTES,
    );
    if let Some((ref cache_root, ref key, archive_size, ref archive_dir, ref entry_file)) =
        cache_ctx
    {
        if is_solid_cacheable_archive(archive_path)
            && archive_size <= max_solid_archive
            && !archive_dir.join(".solid_ready").is_file()
        {
            match ARCHIVE_CACHE_FLIGHTS.claim(key.clone()) {
                FlightTicket::Leader(_guard) => {
                    if !entry_file.is_file() {
                        let _ = try_populate_solid_archive_cache(
                            &bin,
                            archive_path,
                            effective_pwd,
                            cache_root,
                            archive_dir,
                        );
                    }
                }
                FlightTicket::Follower(signal) => {
                    let _ = wait_flight_signal(&signal, SEVENZ_STREAM_TIMEOUT);
                }
            }
            if let Some(bytes) = read_cached_archive_bytes(archive_dir, entry_file, false) {
                return Ok(bytes);
            }
        }
    }

    let buffer = stream_archive_entry_via_7z(&bin, archive_path, &clean_entry, effective_pwd)?;
    if let Some((ref cache_root, _, _, ref archive_dir, ref entry_file)) = cache_ctx {
        store_cached_archive_bytes(cache_root, archive_dir, entry_file, &buffer);
    }
    Ok(buffer)
}

#[derive(Debug, Clone)]
pub struct ArchiveEntryPayload {
    pub bytes: Vec<u8>,
    pub scaled_to_jpeg: bool,
}

pub fn stream_archive_entry_with_max(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
    max_edge: Option<u32>,
) -> Result<ArchiveEntryPayload> {
    let clean_entry = sanitize_and_validate_entry_path(entry_path)?;
    let effective_pwd = password.filter(|p| !p.is_empty());
    let clamped_max = max_edge
        .filter(|&m| m > 0)
        .map(|m| m.clamp(ARCHIVE_ENTRY_MAX_EDGE_MIN, ARCHIVE_ENTRY_MAX_EDGE_MAX));
    let is_image_entry = media_type_for_file(&clean_entry) == Some("image");

    let scaled_cache_ctx = clamped_max.filter(|_| is_image_entry).and_then(|edge| {
        let root = archive_entry_cache_root_path()?;
        let (key, _) = archive_cache_key(archive_path, effective_pwd)?;
        let archive_dir = root.join(&key);
        let scaled_file = archive_dir
            .join("scaled")
            .join(format!("{}_m{edge}.jpg", entry_cache_hash(&clean_entry)));
        Some((root, archive_dir, scaled_file))
    });

    if let Some((_, ref archive_dir, ref scaled_file)) = scaled_cache_ctx {
        if let Some(bytes) = read_cached_archive_bytes(archive_dir, scaled_file, true) {
            return Ok(ArchiveEntryPayload {
                bytes,
                scaled_to_jpeg: true,
            });
        }
    }

    let raw_bytes = stream_archive_entry(archive_path, &clean_entry, effective_pwd)?;
    let Some(edge) = clamped_max.filter(|_| is_image_entry) else {
        return Ok(ArchiveEntryPayload {
            bytes: raw_bytes,
            scaled_to_jpeg: false,
        });
    };

    match crate::image_preview::image_preview_bytes_from_memory(&raw_bytes, edge) {
        Ok(jpeg) => {
            if let Some((ref cache_root, ref archive_dir, ref scaled_file)) = scaled_cache_ctx {
                store_cached_archive_bytes(cache_root, archive_dir, scaled_file, &jpeg);
            }
            Ok(ArchiveEntryPayload {
                bytes: jpeg,
                scaled_to_jpeg: true,
            })
        }
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("concurrency slot busy") || msg.contains("image is too large") {
                return Err(err);
            }
            Ok(ArchiveEntryPayload {
                bytes: raw_bytes,
                scaled_to_jpeg: false,
            })
        }
    }
}

fn stream_archive_entry_via_7z(
    bin: &Path,
    archive_path: &Path,
    clean_entry: &str,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let mut cmd = build_7z_cmd(bin, "e", &["-so", "-mmt=on"], password);
    cmd.arg("--").arg(archive_path).arg(clean_entry);
    let _slot = SevenZSlotGuard::acquire_blocking()?;
    let output = run_cmd_bounded(
        &mut cmd,
        SEVENZ_STREAM_TIMEOUT,
        MAX_ARCHIVE_PREVIEW_BYTES,
        SEVENZ_MAX_STDERR_BYTES,
        true,
    )
    .map_err(|e| match e {
        BoundedCmdError::OutputTooLarge => anyhow!("entry exceeds 50MB in-memory preview limit"),
        other => other.into_anyhow("7z single-entry extraction", Some(SEVENZ_STREAM_TIMEOUT)),
    })?;

    let exit_code = output.status.code();
    if !matches!(exit_code, Some(0 | 1)) || (output.stdout.is_empty() && exit_code != Some(0)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_7z_password_error(&stderr) {
            bail!("解压密码错误");
        }
        let code = exit_code.map_or_else(|| "none".to_string(), |v| v.to_string());
        bail!("failed to stream entry (7z exit {code}): {stderr}");
    }
    Ok(output.stdout)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractOptions {
    pub item_id: Option<i64>,
    pub file_path: Option<String>,
    pub password: Option<String>,
    pub target_mode: String,
    pub custom_folder_name: Option<String>,
    pub recycle_source: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractResponse {
    pub ok: bool,
    pub extracted_count: usize,
    pub target_dir: String,
    pub recycled_source: bool,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_password: Option<String>,
}

fn scan_numbered_volumes<F: Fn(&str) -> Option<usize>>(
    parent_dir: &Path,
    parse_seq: F,
) -> Result<BTreeMap<usize, PathBuf>> {
    let mut numbered = BTreeMap::new();
    for entry in std::fs::read_dir(parent_dir)?.flatten() {
        let p = entry.path();
        if let Some(seq) = p
            .is_file()
            .then(|| p.file_name().and_then(|s| s.to_str()).and_then(&parse_seq))
            .flatten()
            .filter(|&n| n >= 1)
        {
            numbered.insert(seq, p);
        }
    }
    Ok(numbered)
}

fn take_contiguous_volumes(
    mut numbered: BTreeMap<usize, PathBuf>,
    missing_msg: impl Fn(usize) -> String,
) -> Result<(Vec<PathBuf>, usize)> {
    let max_vol = numbered.keys().copied().max().unwrap_or(1);
    let mut vols = Vec::with_capacity(numbered.len());
    for idx in 1..=max_vol {
        let Some(p) = numbered.remove(&idx) else {
            bail!("{}", missing_msg(idx));
        };
        vols.push(p);
    }
    Ok((vols, max_vol))
}

pub fn collect_archive_volumes(archive_path: &Path) -> Result<Vec<PathBuf>> {
    let parent_dir = archive_path
        .parent()
        .ok_or_else(|| anyhow!("archive has no parent directory"))?;
    let file_name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid archive filename"))?;

    static PART_RE: OnceLock<regex::Regex> = OnceLock::new();
    static SPLIT_RE: OnceLock<regex::Regex> = OnceLock::new();

    let collect_split = |num_str: &str,
                         ext: &str,
                         matcher: &dyn Fn(&str) -> Option<usize>|
     -> Result<Vec<PathBuf>> {
        if num_str.parse::<usize>().unwrap_or(0) != 1 {
            bail!("请从第 1 卷开始解压: {file_name}");
        }
        let numbered = scan_numbered_volumes(parent_dir, matcher)?;
        let (vols, _) = take_contiguous_volumes(numbered, |i| format!("分卷压缩包缺失第 {i} 卷"))?;
        verify_volume_sizes_and_headers(&vols, ext, true)?;
        Ok(vols)
    };

    let part_re = PART_RE
        .get_or_init(|| regex::Regex::new(r"(?i)^(.+?)\.part0*(\d+)\.(rar|zip|7z)$").unwrap());
    if let Some(caps) = part_re.captures(file_name) {
        let (prefix, ext) = (caps[1].to_ascii_lowercase(), caps[3].to_ascii_lowercase());
        return collect_split(&caps[2], &ext, &|ename| {
            let ec = part_re.captures(ename)?;
            (ec[1].to_ascii_lowercase() == prefix && ec[3].to_ascii_lowercase() == ext)
                .then(|| ec[2].parse().ok())
                .flatten()
        });
    }

    let split_re = SPLIT_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^(.+?\.(7z|zip|rar|tar|gz|bz2|xz))\.(\d{3,4})$").unwrap()
    });
    if let Some(caps) = split_re.captures(file_name) {
        let (prefix, inner_ext) = (caps[1].to_ascii_lowercase(), caps[2].to_ascii_lowercase());
        return collect_split(&caps[3], &inner_ext, &|ename| {
            let ec = split_re.captures(ename)?;
            (ec[1].to_ascii_lowercase() == prefix)
                .then(|| ec[3].parse().ok())
                .flatten()
        });
    }

    let lower_name = file_name.to_ascii_lowercase();
    if let Some(stem) = lower_name.strip_suffix(".zip") {
        let numbered = scan_numbered_volumes(parent_dir, |ename| {
            let rest = ename
                .to_ascii_lowercase()
                .strip_prefix(stem)?
                .strip_prefix(".z")?
                .to_string();
            (rest.len() >= 2 && rest.chars().all(|c| c.is_ascii_digit()))
                .then(|| rest.parse().ok())
                .flatten()
        })?;
        if !numbered.is_empty() {
            let (mut vols, max_vol) =
                take_contiguous_volumes(numbered, |i| format!("ZIP 分卷压缩包缺失 .z{i:02} 分卷"))?;
            vols.push(archive_path.to_path_buf());
            verify_multivol_zip_eocd(archive_path, max_vol)?;
            return Ok(vols);
        }
        verify_multivol_zip_eocd(archive_path, 0)?;
    } else if let Some(stem) = lower_name.strip_suffix(".rar") {
        let numbered = scan_numbered_volumes(parent_dir, |ename| {
            let rest = ename
                .to_ascii_lowercase()
                .strip_prefix(stem)?
                .strip_prefix('.')?
                .to_string();
            let b = rest.as_bytes();
            (b.len() == 3
                && matches!(b[0], b'r' | b's' | b't')
                && b[1].is_ascii_digit()
                && b[2].is_ascii_digit())
            .then(|| {
                let num: usize = rest[1..].parse().unwrap_or(0);
                ((b[0] - b'r') as usize) * 100 + num + 1
            })
        })?;
        if !numbered.is_empty() {
            let (tail, _) =
                take_contiguous_volumes(numbered, |i| format!("RAR 分卷压缩包缺失分卷 #{i}"))?;
            let mut vols = Vec::with_capacity(tail.len() + 1);
            vols.push(archive_path.to_path_buf());
            vols.extend(tail);
            return Ok(vols);
        }
    }

    Ok(vec![archive_path.to_path_buf()])
}

fn read_7z_sig_header(f: &mut std::fs::File) -> Option<(u64, u64)> {
    let hdr = crate::metadata_extract::read_arr::<32>(f)?;
    if &hdr[0..6] != b"7z\xbc\xaf\x27\x1c" {
        return None;
    }
    Some((
        u64::from_le_bytes(hdr[12..20].try_into().ok()?),
        u64::from_le_bytes(hdr[20..28].try_into().ok()?),
    ))
}

fn verify_volume_sizes_and_headers(
    vols: &[PathBuf],
    ext: &str,
    check_7z_header: bool,
) -> Result<()> {
    let mut sizes = Vec::with_capacity(vols.len());
    for v in vols {
        let len = std::fs::metadata(v)?.len();
        if len == 0 {
            bail!("分卷文件为空 (0 字节): {}", v.display());
        }
        sizes.push(len);
    }
    if sizes.len() >= 3 {
        let first = sizes[0];
        for (i, &sz) in sizes[..sizes.len() - 1].iter().enumerate() {
            if sz != first {
                bail!(
                    "中间分卷 #{} 大小异常 ({sz} != {first} 字节): {}",
                    i + 1,
                    vols[i].display()
                );
            }
        }
        if let Some((&last, last_vol)) = sizes.last().zip(vols.last()) {
            if last > first {
                bail!(
                    "末尾分卷大小异常 ({last} > 首分卷 {first} 字节): {}",
                    last_vol.display()
                );
            }
        }
    } else if sizes.len() == 2 && sizes[0] < sizes[1] {
        bail!(
            "首分卷大小异常 ({} < 末尾分卷 {} 字节): {}",
            sizes[0],
            sizes[1],
            vols[0].display()
        );
    }
    if check_7z_header && ext == "7z" {
        let mut f = std::fs::File::open(&vols[0])?;
        if let Some((next_offset, next_size)) = read_7z_sig_header(&mut f) {
            let expected = 32u64.saturating_add(next_offset).saturating_add(next_size);
            let actual: u64 = sizes.iter().sum();
            if expected > actual {
                bail!("7z 分卷包不完整，缺少末尾分卷 (预期 {expected} 字节，实际 {actual} 字节)");
            }
        }
    }
    Ok(())
}

fn verify_multivol_zip_eocd(zip_path: &Path, z_count: usize) -> Result<()> {
    let mut f = std::fs::File::open(zip_path)?;
    let fsize = f.metadata()?.len();
    let read_len = fsize.min(65558) as usize;
    f.seek(SeekFrom::Start(fsize - read_len as u64))?;
    let mut tail = vec![0u8; read_len];
    f.read_exact(&mut tail)?;
    if let Some(pos) = tail.windows(4).rposition(|w| w == b"PK\x05\x06") {
        if pos + 22 <= tail.len() {
            let disk_num = u16::from_le_bytes([tail[pos + 4], tail[pos + 5]]) as usize;
            if disk_num != 0xFFFF && disk_num != z_count {
                bail!("ZIP 分卷包缺失分卷: 预期 {disk_num} 个 .zXX 分卷，实际只有 {z_count} 个");
            }
        }
    }
    Ok(())
}

static SEVENZ_ENCRYPTED_CACHE: BoundedTtlCache<(String, i64, u64), bool> =
    BoundedTtlCache::new(32_768, None);

pub fn is_extractable_archive(
    file_path: &str,
    file_name: &str,
    file_size: i64,
    file_mtime: f64,
) -> bool {
    is_extractable_archive_with_roots(file_path, file_name, file_size, file_mtime, None)
}

pub fn is_extractable_archive_with_roots(
    file_path: &str,
    file_name: &str,
    file_size: i64,
    file_mtime: f64,
    roots: Option<&MediaRoots>,
) -> bool {
    let effective_name = if file_name.trim().is_empty() {
        file_path.rsplit(['/', '\\']).next().unwrap_or(file_path)
    } else {
        file_name
    };
    if crate::media_type::is_secondary_archive_volume(effective_name) {
        return false;
    }
    if !crate::media_type::is_7z_archive_filename(effective_name) {
        return true;
    }
    is_7z_archive_encrypted_cached(file_path, file_size, file_mtime, roots)
}

fn is_7z_archive_encrypted_cached(
    file_path: &str,
    file_size: i64,
    file_mtime: f64,
    roots: Option<&MediaRoots>,
) -> bool {
    let key = (file_path.to_string(), file_size, file_mtime.to_bits());
    if let Some(cached) = SEVENZ_ENCRYPTED_CACHE.get(&key) {
        return cached;
    }
    let path = Path::new(file_path);
    let owned_roots;
    let resolved = if path.is_file() {
        Some(path.to_path_buf())
    } else {
        let roots = match roots {
            Some(r) => r,
            None => {
                owned_roots = crate::media_roots::env_media_roots();
                &owned_roots
            }
        };
        roots
            .map_to_real(file_path)
            .ok()
            .filter(|m| m.is_file())
            .or_else(|| crate::media_serve::resolve_allowed_path(file_path, roots).ok())
    };
    if let Some(encrypted) = resolved.as_deref().and_then(is_7z_archive_encrypted_inner) {
        SEVENZ_ENCRYPTED_CACHE.insert(key, encrypted);
        return encrypted;
    }
    false
}

pub fn is_7z_archive_encrypted(archive_path: &Path) -> bool {
    is_7z_archive_encrypted_inner(archive_path).unwrap_or(false)
}

fn is_7z_archive_encrypted_inner(archive_path: &Path) -> Option<bool> {
    let mut f = std::fs::File::open(archive_path).ok()?;
    let Some((next_offset, next_size)) = read_7z_sig_header(&mut f) else {
        return Some(false);
    };
    if next_size == 0 || next_size > 16 * 1024 * 1024 {
        return Some(false);
    }
    let read_and_check = |file: &mut std::fs::File, start: u64| -> Option<bool> {
        file.seek(SeekFrom::Start(start)).ok()?;
        let buf = crate::metadata_extract::read_vec(file, next_size as usize)?;
        Some(check_7z_next_header_encrypted(
            file,
            start,
            next_offset,
            &buf,
            archive_path,
        ))
    };
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let nh_abs_start = 32u64.saturating_add(next_offset);
    if nh_abs_start.saturating_add(next_size) <= file_len {
        return read_and_check(&mut f, nh_abs_start);
    }
    let vols = collect_archive_volumes(archive_path).ok()?;
    let mut lf = std::fs::File::open(vols.last()?).ok()?;
    let last_len = lf.metadata().map(|m| m.len()).unwrap_or(0);
    if last_len >= next_size {
        if let Some(enc) = read_and_check(&mut lf, last_len - next_size) {
            return Some(enc);
        }
    }
    inspect_archive(archive_path, None)
        .map(|res| res.is_encrypted)
        .ok()
}

fn decode_7z_encoded_header(
    file: &mut std::fs::File,
    nh_file_offset: u64,
    next_offset: u64,
    nh: &[u8],
) -> Option<Vec<u8>> {
    if nh.len() < 12 || nh[0] != 0x17 || nh[1] != 0x06 {
        return None;
    }
    let (pack_pos, _) = read_7z_varint(&nh[2..])?;
    let lzma_idx = nh.windows(4).position(|w| w == [0x03, 0x01, 0x01, 0x05])?;
    let props = nh.get(lzma_idx + 4..lzma_idx + 9)?;
    let delta = next_offset.checked_sub(pack_pos)?;
    file.seek(SeekFrom::Start(nh_file_offset.checked_sub(delta)?))
        .ok()?;
    let packed = crate::metadata_extract::read_vec(file, delta.min(32_768) as usize)?;
    lzma1_decompress_prefix(props, &packed, 8192)
}

fn check_7z_next_header_encrypted(
    file: &mut std::fs::File,
    nh_file_offset: u64,
    next_offset: u64,
    next_header: &[u8],
    archive_path: &Path,
) -> bool {
    if next_header.windows(4).any(|w| w == SEVENZ_AES_METHOD_ID) {
        return true;
    }
    if next_header.first() == Some(&0x01) {
        return false;
    }
    if let Some(decoded) = decode_7z_encoded_header(file, nh_file_offset, next_offset, next_header)
        .filter(|d| d.first() == Some(&0x01))
    {
        return decoded.windows(4).any(|w| w == SEVENZ_AES_METHOD_ID);
    }
    inspect_archive(archive_path, None)
        .map(|res| res.is_encrypted)
        .unwrap_or(false)
}

fn read_7z_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let mask_bits = first.leading_ones() as usize;
    if mask_bits == 0 {
        return Some((first as u64, 1));
    }
    if buf.len() < 1 + mask_bits {
        return None;
    }
    if mask_bits == 8 {
        return Some((u64::from_le_bytes(buf[1..9].try_into().ok()?), 9));
    }
    let high = (first & ((1u8 << (8 - mask_bits)) - 1)) as u64;
    let low = (0..mask_bits).fold(0u64, |acc, i| acc | ((buf[1 + i] as u64) << (8 * i)));
    Some((low | (high << (8 * mask_bits)), 1 + mask_bits))
}

struct LzmaRangeDecoder<'a> {
    src: &'a [u8],
    pos: usize,
    rng: u32,
    code: u32,
    probs: Vec<u16>,
}

impl<'a> LzmaRangeDecoder<'a> {
    fn normalize(&mut self) {
        if self.rng < 0x0100_0000 {
            self.rng <<= 8;
            self.code = (self.code << 8) | (*self.src.get(self.pos).unwrap_or(&0) as u32);
            self.pos += 1;
        }
    }

    fn bit(&mut self, idx: usize) -> usize {
        self.normalize();
        let ttt = self.probs[idx] as u32;
        let bound = (self.rng >> 11) * ttt;
        if self.code < bound {
            self.rng = bound;
            self.probs[idx] = (ttt + ((2048 - ttt) >> 5)) as u16;
            0
        } else {
            self.rng -= bound;
            self.code -= bound;
            self.probs[idx] = (ttt - (ttt >> 5)) as u16;
            1
        }
    }

    fn tree(&mut self, base: usize, bits: usize) -> usize {
        let m = (0..bits).fold(1usize, |m, _| (m << 1) | self.bit(base + m));
        m - (1usize << bits)
    }

    fn rev_tree(&mut self, base: usize, bits: usize) -> usize {
        let (mut m, mut res) = (1usize, 0usize);
        for i in 0..bits {
            let b = self.bit(base + m);
            m = (m << 1) | b;
            res |= b << i;
        }
        res
    }

    fn decode_len(&mut self, base: usize, pos_state: usize) -> usize {
        if self.bit(base) == 0 {
            self.tree(base + 2 + (pos_state << 3), 3)
        } else if self.bit(base + 1) == 0 {
            8 + self.tree(base + 130 + (pos_state << 3), 3)
        } else {
            16 + self.tree(base + 258, 8)
        }
    }

    fn direct_bits(&mut self, count: usize) -> usize {
        let mut res = 0usize;
        for _ in 0..count {
            self.normalize();
            self.rng >>= 1;
            if self.code >= self.rng {
                self.code -= self.rng;
                res = (res << 1) | 1;
            } else {
                res <<= 1;
            }
        }
        res
    }
}

fn lzma1_decompress_prefix(props: &[u8], src: &[u8], out_limit: usize) -> Option<Vec<u8>> {
    if props.len() < 5 || src.len() < 5 || props[0] >= 225 {
        return None;
    }
    let d = props[0] as usize;
    let (lc, lp, pb) = (d % 9, (d / 9) % 5, d / 45);
    let mut dec = LzmaRangeDecoder {
        src,
        pos: 5,
        rng: 0xFFFF_FFFF,
        code: u32::from_be_bytes([src[1], src[2], src[3], src[4]]),
        probs: vec![1024u16; 1846 + (768 << (lc + lp))],
    };
    let mut out = Vec::with_capacity(out_limit);
    let (mut state, mut rep0, mut rep1, mut rep2, mut rep3) =
        (0usize, 1usize, 1usize, 1usize, 1usize);
    let (pos_mask, lp_mask) = ((1usize << pb) - 1, (1usize << lp) - 1);

    while out.len() < out_limit && dec.pos <= src.len() + 5 {
        let pos_state = out.len() & pos_mask;
        if dec.bit((state << 4) + pos_state) == 0 {
            let prev_byte = *out.last().unwrap_or(&0) as usize;
            let lit_base = 1846 + 768 * (((out.len() & lp_mask) << lc) + (prev_byte >> (8 - lc)));
            let mut sym = 1usize;
            if state >= 7 {
                let mut match_byte =
                    out.get(out.len().wrapping_sub(rep0)).copied().unwrap_or(0) as usize;
                while sym < 0x100 {
                    let mb = (match_byte >> 7) & 1;
                    match_byte = (match_byte << 1) & 0xFF;
                    let b = dec.bit(lit_base + ((1 + mb) << 8) + sym);
                    sym = (sym << 1) | b;
                    if mb != b {
                        break;
                    }
                }
            }
            while sym < 0x100 {
                sym = (sym << 1) | dec.bit(lit_base + sym);
            }
            out.push((sym & 0xFF) as u8);
            state = if state < 4 {
                0
            } else if state < 10 {
                state - 3
            } else {
                state - 6
            };
        } else {
            let length = if dec.bit(192 + state) == 1 {
                if dec.bit(204 + state) == 0 {
                    if dec.bit(240 + (state << 4) + pos_state) == 0 {
                        state = if state < 7 { 9 } else { 11 };
                        let Some(&b) = out.get(out.len().wrapping_sub(rep0)) else {
                            break;
                        };
                        out.push(b);
                        continue;
                    }
                } else {
                    let dist = if dec.bit(216 + state) == 0 {
                        rep1
                    } else {
                        let d = if dec.bit(228 + state) == 0 {
                            rep2
                        } else {
                            std::mem::replace(&mut rep3, rep2)
                        };
                        rep2 = rep1;
                        d
                    };
                    rep1 = rep0;
                    rep0 = dist;
                }
                state = if state < 7 { 8 } else { 11 };
                dec.decode_len(1332, pos_state) + 2
            } else {
                rep3 = rep2;
                rep2 = rep1;
                rep1 = rep0;
                let len = dec.decode_len(818, pos_state) + 2;
                state = if state < 7 { 7 } else { 10 };
                let pos_slot = dec.tree(432 + ((len - 2).min(3) << 6), 6);
                let dist = if pos_slot >= 4 {
                    let num_direct = (pos_slot >> 1) - 1;
                    let mut d = (2 | (pos_slot & 1)) << num_direct;
                    if pos_slot < 14 {
                        d += dec.rev_tree(688 + d - pos_slot - 1, num_direct);
                    } else {
                        d += (dec.direct_bits(num_direct - 4) << 4) + dec.rev_tree(802, 4);
                    }
                    d
                } else {
                    pos_slot
                };
                if dist == 0xFFFF_FFFF {
                    break;
                }
                rep0 = dist.saturating_add(1);
                len
            };
            for _ in 0..length {
                if out.len() >= out_limit {
                    break;
                }
                let Some(&b) = out.get(out.len().wrapping_sub(rep0)) else {
                    return (!out.is_empty()).then_some(out);
                };
                out.push(b);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

pub struct PreparedExtractResult {
    pub response: ExtractResponse,
    pub all_volumes: Vec<PathBuf>,
}

pub fn extract_archive_prepared(
    roots: &MediaRoots,
    archive_path: &Path,
    password: Option<&str>,
    candidate_passwords: &[String],
    target_mode: &str,
    custom_folder_name: Option<&str>,
) -> Result<PreparedExtractResult> {
    let bin = find_7z_binary()?;
    let max_bytes = env_parse_pos(
        "ARCHIVE_7Z_MAX_EXTRACT_BYTES",
        DEFAULT_MAX_EXTRACT_UNCOMPRESSED_BYTES,
    );
    extract_archive_with_limits(
        roots,
        archive_path,
        password,
        candidate_passwords,
        target_mode,
        custom_folder_name,
        &bin,
        SEVENZ_EXTRACT_TIMEOUT,
        max_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_archive_with_limits(
    roots: &MediaRoots,
    archive_path: &Path,
    password: Option<&str>,
    candidate_passwords: &[String],
    target_mode: &str,
    custom_folder_name: Option<&str>,
    bin: &Path,
    extract_timeout: Duration,
    max_uncompressed_bytes: u64,
) -> Result<PreparedExtractResult> {
    let all_volumes = collect_archive_volumes(archive_path)?;
    let parent_dir = archive_path
        .parent()
        .ok_or_else(|| anyhow!("archive has no parent directory"))?;

    let final_target_dir = if target_mode == "new_folder" {
        let stem = archive_path
            .file_name()
            .map(|s| {
                crate::media_type::strip_archive_volume_suffix(&s.to_string_lossy()).to_string()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unpacked".to_string());
        let folder_name = custom_folder_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&stem);
        let safe_name: String = folder_name
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let trimmed = safe_name.trim().trim_matches('.');
        parent_dir.join(if trimmed.is_empty() {
            "unpacked"
        } else {
            trimmed
        })
    } else {
        parent_dir.to_path_buf()
    };

    if !path_under_authorized_roots(&final_target_dir, roots) {
        bail!("target directory is outside authorized media roots");
    }

    let explicit_pwd = password.map(str::trim).filter(|p| !p.is_empty());
    let inspection = inspect_archive_with_bin_and_candidates(
        bin,
        archive_path,
        explicit_pwd,
        candidate_passwords,
        SEVENZ_INSPECT_TIMEOUT.min(extract_timeout),
        SEVENZ_VERIFY_TIMEOUT.min(extract_timeout),
    )
    .map_err(|err| {
        let msg = err.to_string();
        if is_7z_missing_volume_error(&msg) {
            anyhow!("分卷压缩包不完整或缺失分卷: {msg}")
        } else {
            err
        }
    })?;

    if inspection.header_encrypted
        || (explicit_pwd.is_none()
            && inspection.is_encrypted
            && inspection.matched_password.is_none())
    {
        bail!("解压密码错误");
    }
    if inspection.stats.total_uncompressed_bytes > max_uncompressed_bytes {
        bail!(
            "压缩包解压总大小超限 ({} bytes > {} bytes)",
            inspection.stats.total_uncompressed_bytes,
            max_uncompressed_bytes
        );
    }
    if let Some(first_unsafe) = inspection.unsafe_entries.first() {
        bail!("压缩包包含不安全条目，已拒绝解压: {first_unsafe}");
    }
    for entry in &inspection.entries {
        if let Err(reason) = validate_archive_entry_path(&entry.path) {
            bail!("压缩包包含不安全条目，已拒绝解压: {}: {reason}", entry.path);
        }
    }

    let staging_dir = parent_dir.join(format!(".extracting_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging_dir)
        .with_context(|| format!("create staging dir: {}", staging_dir.display()))?;
    let mut staging_guard = TempPathGuard::dir(staging_dir.clone());

    let effective_pwd = inspection.matched_password.as_deref().or(explicit_pwd);
    let matched_password = inspection
        .is_encrypted
        .then(|| {
            inspection
                .matched_password
                .clone()
                .or_else(|| explicit_pwd.map(str::to_string))
        })
        .flatten();

    let mut cmd = build_7z_cmd(bin, "x", &["-y", "-bso0", "-mmt=on"], effective_pwd);
    cmd.arg(format!("-o{}", staging_dir.display()))
        .arg("--")
        .arg(archive_path);
    let output = run_7z_slotted(
        &mut cmd,
        extract_timeout,
        SEVENZ_EXTRACT_MAX_STDOUT_BYTES,
        "7z extract command",
    )?;
    if !output.status.success() {
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        if is_7z_password_error(&stderr_str) {
            bail!("解压密码错误");
        }
        if is_7z_missing_volume_error(&stderr_str) {
            bail!("分卷压缩包不完整或缺失分卷: {stderr_str}");
        }
        bail!("解压执行失败: {stderr_str}");
    }

    clean_staging_junk(&staging_dir);
    repair_staging_mojibake(&staging_dir);
    flatten_single_wrapper(&staging_dir)?;

    let extracted_count = count_staged_files(&staging_dir);
    if !final_target_dir.exists() && std::fs::rename(&staging_dir, &final_target_dir).is_ok() {
        staging_guard.disarm();
    } else {
        std::fs::create_dir_all(&final_target_dir)
            .with_context(|| format!("create final target dir: {}", final_target_dir.display()))?;
        move_staging_to_target(&staging_dir, &final_target_dir)?;
    }

    Ok(PreparedExtractResult {
        response: ExtractResponse {
            ok: true,
            extracted_count,
            target_dir: final_target_dir.to_string_lossy().into_owned(),
            recycled_source: false,
            message: None,
            matched_password,
        },
        all_volumes,
    })
}

pub fn recycle_archive_volumes(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    all_volumes: &[PathBuf],
) -> bool {
    let prefer_system = crate::recycle::get_recycle_target_setting(conn) != "app";
    let mut recycled = false;
    for vol_path in all_volumes.iter().filter(|p| p.exists()) {
        let vol_str = vol_path.to_string_lossy();
        match crate::media_serve::delete_item_to_recycle(conn, &vol_str, roots) {
            Ok(_) => recycled = true,
            Err((axum::http::StatusCode::NOT_FOUND, _))
                if crate::media_serve::move_into_recycle(vol_path, Some(roots), prefer_system)
                    .is_ok() =>
            {
                recycled = true;
            }
            Err(_) => {}
        }
    }
    recycled
}

pub fn extract_archive(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    archive_path: &Path,
    password: Option<&str>,
    target_mode: &str,
    custom_folder_name: Option<&str>,
    recycle_source: bool,
) -> Result<ExtractResponse> {
    let explicit_pwd = password.map(str::trim).filter(|p| !p.is_empty());
    let artist_id = lookup_artist_id_for_archive(conn, archive_path);
    let candidates = if explicit_pwd.is_none() {
        collect_candidate_passwords(Some(conn), artist_id, archive_path)
    } else {
        Vec::new()
    };
    let mut prepared = extract_archive_prepared(
        roots,
        archive_path,
        password,
        &candidates,
        target_mode,
        custom_folder_name,
    )?;
    if let (Some(aid), Some(ref pwd)) = (artist_id, &prepared.response.matched_password) {
        record_artist_archive_password(conn, aid, pwd);
    }
    if recycle_source {
        prepared.response.recycled_source =
            recycle_archive_volumes(conn, roots, &prepared.all_volumes);
    }
    Ok(prepared.response)
}

fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x0400) != 0
    }
    #[cfg(not(windows))]
    false
}

fn clean_staging_junk(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if is_symlink_or_reparse_point(&meta) {
            if std::fs::remove_file(&p).is_err() {
                let _ = std::fs::remove_dir(&p);
            }
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            fname.as_str(),
            "__MACOSX" | ".DS_Store" | "Thumbs.db" | "desktop.ini"
        ) {
            let _ = if meta.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        } else if meta.is_dir() {
            clean_staging_junk(&p);
        }
    }
}

fn read_dir_entries(dir: &Path, label: &str) -> Result<Vec<std::fs::DirEntry>> {
    std::fs::read_dir(dir)
        .with_context(|| format!("read {label} '{}'", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("iterate {label} '{}'", dir.display()))
}

fn flatten_single_wrapper(staging_dir: &Path) -> Result<()> {
    let non_hidden: Vec<_> = read_dir_entries(staging_dir, "staging dir")?
        .into_iter()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    if non_hidden.len() == 1
        && non_hidden[0]
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
    {
        let single_dir = non_hidden[0].path();
        let temp_dir = staging_dir.join(format!(".flatten_{}", uuid::Uuid::new_v4().simple()));
        std::fs::rename(&single_dir, &temp_dir)
            .with_context(|| format!("stage wrapper dir '{}' for flatten", single_dir.display()))?;
        for child in read_dir_entries(&temp_dir, "wrapper dir")? {
            let dest = staging_dir.join(child.file_name());
            std::fs::rename(child.path(), &dest).with_context(|| {
                format!(
                    "flatten '{}' -> '{}'",
                    child.path().display(),
                    dest.display()
                )
            })?;
        }
        std::fs::remove_dir(&temp_dir)
            .with_context(|| format!("remove empty flattened wrapper '{}'", temp_dir.display()))?;
    }
    Ok(())
}

fn count_staged_files(root: &Path) -> usize {
    walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .count()
}

fn move_staging_to_target(staging_dir: &Path, target_dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(staging_dir)
        .context("read staging directory")?
        .flatten()
    {
        let Ok(ft) = entry.file_type() else { continue };
        let src = entry.path();
        if ft.is_symlink() {
            let _ = std::fs::remove_file(&src);
            continue;
        }
        let name = entry.file_name();
        let mut dest = target_dir.join(&name);
        if dest.exists() {
            let (stem, ext) = if src.is_dir() {
                (name.to_string_lossy().into_owned(), String::new())
            } else {
                (
                    src.file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    src.extension()
                        .map(|s| format!(".{}", s.to_string_lossy()))
                        .unwrap_or_default(),
                )
            };
            dest = (1..1000)
                .map(|idx| target_dir.join(format!("{stem} ({idx}){ext}")))
                .find(|c| !c.exists())
                .unwrap_or_else(|| {
                    target_dir.join(format!("{stem}_{}{ext}", uuid::Uuid::new_v4().simple()))
                });
        }
        if std::fs::rename(&src, &dest).is_err() {
            if src.is_dir() {
                copy_dir_recursive(&src, &dest)?;
                let _ = std::fs::remove_dir_all(&src);
            } else {
                std::fs::copy(&src, &dest)?;
                let _ = std::fs::remove_file(&src);
            }
        }
        count += 1;
    }
    Ok(count)
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let (sp, dp) = (entry.path(), dest.join(entry.file_name()));
        if ft.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            std::fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

const CP437_HIGH_CHARS: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{00A0}',
];

fn encode_cp437_exact(s: &str) -> Option<Vec<u8>> {
    s.chars()
        .map(|ch| {
            let cp = ch as u32;
            if cp < 0x80 {
                Some(cp as u8)
            } else {
                CP437_HIGH_CHARS
                    .iter()
                    .position(|&c| c == ch)
                    .map(|i| (0x80 + i) as u8)
            }
        })
        .collect()
}

fn encode_latin1_exact(s: &str) -> Option<Vec<u8>> {
    s.chars().map(|ch| u8::try_from(ch as u32).ok()).collect()
}

fn encode_encoding_exact(s: &str, enc: &'static encoding_rs::Encoding) -> Option<Vec<u8>> {
    let (cow, _, had_err) = enc.encode(s);
    (!had_err).then(|| cow.into_owned())
}

fn char_quality_score(s: &str) -> f64 {
    if s.is_empty() || s.contains('\u{FFFD}') {
        return -1000.0;
    }
    let mut score = 0.0;
    for ch in s.chars() {
        let cp = ch as u32;
        if cp < 0x20 || cp == 0x7F {
            return -1000.0;
        }
        score += match cp {
            0..=0x7F => 0.5,
            0x3040..=0x30FF | 0x3000..=0x303F | 0xFF01..=0xFF5E => 3.0,
            0xFF61..=0xFF9F => -2.0,
            0x0080..=0x024F | 0x2500..=0x257F => -4.0,
            0x4E00..=0x9FFF => {
                let mut buf = [0u8; 4];
                let (gbk, _, err) = encoding_rs::GBK.encode(ch.encode_utf8(&mut buf));
                if !err
                    && gbk.len() == 2
                    && (0xB0..=0xF7).contains(&gbk[0])
                    && (0xA1..=0xFE).contains(&gbk[1])
                {
                    2.0
                } else {
                    -2.5
                }
            }
            _ => 0.5,
        };
    }
    score
}

pub fn try_recover_mojibake(name: &str) -> Option<String> {
    if name.is_empty() || name.is_ascii() || name.contains('\u{FFFD}') {
        return None;
    }
    let mut best_score = char_quality_score(name);
    let mut best_name = None;
    let raw_candidates = [
        encode_encoding_exact(name, encoding_rs::GBK),
        encode_encoding_exact(name, encoding_rs::GB18030),
        encode_encoding_exact(name, encoding_rs::SHIFT_JIS),
        encode_cp437_exact(name),
        encode_latin1_exact(name),
    ];
    for raw in raw_candidates.into_iter().flatten() {
        for enc in [
            encoding_rs::UTF_8,
            encoding_rs::SHIFT_JIS,
            encoding_rs::GB18030,
        ] {
            let Some(cand) = enc
                .decode_without_bom_handling_and_without_replacement(&raw)
                .map(|c| c.into_owned())
            else {
                continue;
            };
            if cand == name
                || cand.is_empty()
                || matches!(cand.as_str(), "." | "..")
                || cand.contains(['\0', '/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            {
                continue;
            }
            let sc = char_quality_score(&cand);
            if sc > best_score + 2.0 {
                best_score = sc;
                best_name = Some(cand);
            }
        }
    }
    best_name
}

pub(crate) fn repair_staging_mojibake(root_dir: &Path) -> usize {
    let mut paths: Vec<PathBuf> = walkdir::WalkDir::new(root_dir)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok().map(|entry| entry.into_path()))
        .collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.components().count()));

    let mut fixed = 0usize;
    for p in paths {
        if !p.exists() {
            continue;
        }
        let (Some(name), Some(parent)) = (p.file_name().and_then(|s| s.to_str()), p.parent())
        else {
            continue;
        };
        let Some(recovered) = try_recover_mojibake(name) else {
            continue;
        };
        let target = parent.join(&recovered);
        if !target.exists() {
            if std::fs::rename(&p, &target).is_ok() {
                fixed += 1;
            }
        } else if p.is_dir() && target.is_dir() && move_staging_to_target(&p, &target).is_ok() {
            let _ = std::fs::remove_dir_all(&p);
            fixed += 1;
        }
    }
    fixed
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdStorageCompressItemResult {
    pub item_id: Option<i64>,
    pub source_name: String,
    pub archive_name: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub saved_bytes: i64,
    pub recycled_source: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdStorageCompressResponse {
    pub ok: bool,
    pub compressed_count: usize,
    pub failed_count: usize,
    pub saved_bytes: i64,
    pub results: Vec<ColdStorageCompressItemResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

pub fn is_compressible_raw_source_file(path: &Path) -> bool {
    has_ext_ci(path, &["psd", "psb", "clip"])
}

pub struct ColdStoragePackedArchive {
    pub source_name: String,
    pub archive_name: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub saved_bytes: i64,
}

pub fn compress_source_file_to_7z(
    roots: &MediaRoots,
    source_path: &Path,
) -> Result<ColdStoragePackedArchive> {
    let bin = find_7z_binary()?;
    compress_source_file_to_7z_with_limits(
        roots,
        source_path,
        &bin,
        SEVENZ_COMPRESS_TIMEOUT,
        SEVENZ_COMPRESS_VERIFY_TIMEOUT,
    )
}

fn compress_source_file_to_7z_with_limits(
    roots: &MediaRoots,
    source_path: &Path,
    bin: &Path,
    compress_timeout: Duration,
    verify_timeout: Duration,
) -> Result<ColdStoragePackedArchive> {
    if !path_under_authorized_roots(source_path, roots) {
        bail!("source path is outside authorized media roots");
    }
    if !source_path.is_file() {
        bail!("源文件不存在: {}", source_path.display());
    }
    if !is_compressible_raw_source_file(source_path) {
        bail!("仅支持压缩未归档的 .psd / .psb / .clip 源文件");
    }
    let parent_dir = source_path
        .parent()
        .ok_or_else(|| anyhow!("invalid source parent directory"))?;
    let source_name = path_file_name_string(source_path);
    let stem = source_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "source".to_string());
    let original_size = std::fs::metadata(source_path)
        .with_context(|| format!("stat source file: {}", source_path.display()))?
        .len();

    let final_7z = std::iter::once(parent_dir.join(format!("{stem}.7z")))
        .chain((1usize..).map(|idx| {
            let suffix = if idx == 1 {
                String::new()
            } else {
                format!("_{idx}")
            };
            parent_dir.join(format!("{stem}_source{suffix}.7z"))
        }))
        .find(|cand| !cand.exists())
        .ok_or_else(|| anyhow!("failed to find unique output path for 7z archive"))?;

    let temp_7z = parent_dir.join(format!(".compressing_{}.7z", uuid::Uuid::new_v4().simple()));
    let _ = std::fs::remove_file(&temp_7z);
    let mut temp_guard = TempPathGuard::file(temp_7z.clone());

    let mut compress_cmd = Command::new(bin);
    compress_cmd
        .args([
            "a",
            "-t7z",
            "-mx=5",
            "-m0=lzma2",
            "-y",
            "-bsp0",
            "-bd",
            "--",
        ])
        .arg(&temp_7z)
        .arg(source_path);
    let compress_out = run_7z_slotted(
        &mut compress_cmd,
        compress_timeout,
        SEVENZ_VERIFY_MAX_STDOUT_BYTES,
        "7z compress command",
    )?;
    if !compress_out.status.success() {
        bail!(
            "7z 压缩失败: {}",
            String::from_utf8_lossy(&compress_out.stderr)
        );
    }

    let mut verify_cmd = Command::new(bin);
    verify_cmd
        .args(["t", "-y", "-bsp0", "-bd", "--"])
        .arg(&temp_7z);
    let verify_out = run_7z_slotted(
        &mut verify_cmd,
        verify_timeout,
        SEVENZ_VERIFY_MAX_STDOUT_BYTES,
        "7z verify command",
    )?;
    let compressed_size = std::fs::metadata(&temp_7z).map(|m| m.len()).unwrap_or(0);
    if !verify_out.status.success() || compressed_size == 0 {
        bail!(
            "7z 完整性校验未通过: {}",
            String::from_utf8_lossy(&verify_out.stderr)
        );
    }

    std::fs::rename(&temp_7z, &final_7z).context("publish compressed .7z archive")?;
    temp_guard.disarm();

    let archive_name = path_file_name_string(&final_7z);
    Ok(ColdStoragePackedArchive {
        source_name,
        archive_name,
        original_size,
        compressed_size,
        saved_bytes: (original_size as i64).saturating_sub(compressed_size as i64),
    })
}

pub fn recycle_compressed_source_file(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    source_path: &Path,
) -> bool {
    recycle_archive_volumes(conn, roots, &[source_path.to_path_buf()])
}

pub fn compress_source_file_cold_storage(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    item_id: Option<i64>,
    source_path: &Path,
) -> Result<ColdStorageCompressItemResult> {
    let packed = compress_source_file_to_7z(roots, source_path)?;
    let recycled_source = recycle_compressed_source_file(conn, roots, source_path);
    Ok(ColdStorageCompressItemResult {
        item_id,
        source_name: packed.source_name,
        archive_name: packed.archive_name,
        original_size: packed.original_size,
        compressed_size: packed.compressed_size,
        saved_bytes: packed.saved_bytes,
        recycled_source,
    })
}

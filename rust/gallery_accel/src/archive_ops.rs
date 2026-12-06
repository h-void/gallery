//! 7-Zip archive operations: inspection, single-entry streaming, and safe extraction.
//!
//! Works across fnOS NAS (using bundled `7zz`) and Windows development environments (using `7z.exe`).

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::media_type::media_type_for_file;

static CACHED_7Z_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();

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

fn max_extract_uncompressed_bytes() -> u64 {
    std::env::var("ARCHIVE_7Z_MAX_EXTRACT_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_EXTRACT_UNCOMPRESSED_BYTES)
}

fn sevenz_gate() -> &'static (Mutex<usize>, Condvar) {
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn sevenz_max_concurrency() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("ARCHIVE_7Z_MAX_CONCURRENCY")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|&value| value > 0)
            .unwrap_or(4)
    })
}

/// Bounds concurrent `7z` child processes so a burst of archive previews or
/// inspections cannot spawn unbounded decompression processes.
struct SevenZSlotGuard;

impl SevenZSlotGuard {
    fn acquire_blocking() -> Result<Self> {
        let (lock, condvar) = sevenz_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + SEVENZ_SLOT_WAIT;
        while *active >= sevenz_max_concurrency() {
            let now = Instant::now();
            if now >= deadline {
                bail!("7-Zip concurrency slot busy for over {SEVENZ_SLOT_WAIT:?}");
            }
            let (guard, _) = condvar
                .wait_timeout(active, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            active = guard;
        }
        *active += 1;
        Ok(SevenZSlotGuard)
    }
}

impl Drop for SevenZSlotGuard {
    fn drop(&mut self) {
        let (lock, condvar) = sevenz_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        condvar.notify_one();
    }
}

/// Drain a pipe into a bounded buffer, discarding any bytes past `max_bytes`
/// so a chatty subprocess can never deadlock on a full OS pipe.
fn read_bounded_and_drain<R: std::io::Read>(
    mut reader: R,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    reader.by_ref().take(max_bytes).read_to_end(&mut buf)?;
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    Ok(buf)
}

fn wait_child_until(
    child: &mut std::process::Child,
    deadline: Instant,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut polls = 0u32;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let step = if polls < 20 {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(25)
        };
        polls = polls.saturating_add(1);
        std::thread::sleep(step.min(deadline - now));
    }
}

/// Spawn `cmd` with null stdin and piped stdout/stderr, wait up to `timeout`,
/// kill+reap on timeout or wait failure, and ALWAYS join both drain threads
/// on every exit path.
fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: u64,
    max_stderr_bytes: u64,
    label: &str,
) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {label}"))?;

    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("missing child stdio pipe for {label}");
    };

    let stdout_drain =
        std::thread::spawn(move || read_bounded_and_drain(stdout_pipe, max_stdout_bytes));
    let stderr_drain =
        std::thread::spawn(move || read_bounded_and_drain(stderr_pipe, max_stderr_bytes));

    let deadline = Instant::now() + timeout;
    let wait_res = wait_child_until(&mut child, deadline);
    match wait_res {
        Ok(Some(status)) => {
            let stdout = stdout_drain
                .join()
                .ok()
                .and_then(|res| res.ok())
                .unwrap_or_default();
            let stderr = stderr_drain
                .join()
                .ok()
                .and_then(|res| res.ok())
                .unwrap_or_default();
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            bail!("{label} timed out after {}s", timeout.as_secs());
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            Err(err).with_context(|| format!("wait for {label}"))
        }
    }
}

/// Locate 7-Zip executable on the system or bundled in package.
pub fn find_7z_binary() -> Result<PathBuf> {
    if let Some(cached) = CACHED_7Z_BIN.get() {
        return cached
            .clone()
            .ok_or_else(|| anyhow!("7-Zip executable (7zz / 7z) not found"));
    }

    let found = resolve_7z_binary_path();
    let _ = CACHED_7Z_BIN.set(found.clone());
    found.ok_or_else(|| anyhow!("7-Zip executable (7zz / 7z) not found"))
}

fn resolve_7z_binary_path() -> Option<PathBuf> {
    // 1. Explicit environment override
    if let Ok(env_path) = std::env::var("GALLERY_7Z_PATH") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }

    // 2. Check current executable directory (for fnOS packaged bin/7zz)
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            #[cfg(unix)]
            {
                let cand = parent.join("7zz");
                if cand.is_file() {
                    return Some(cand);
                }
            }
            #[cfg(windows)]
            {
                let cand = parent.join("7z.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }

    // 3. Check repository / package relative paths from current_dir and parents
    let mut check_roots = Vec::new();
    if let Ok(cur) = std::env::current_dir() {
        check_roots.push(cur.clone());
        if let Some(p1) = cur.parent() {
            check_roots.push(p1.to_path_buf());
            if let Some(p2) = p1.parent() {
                check_roots.push(p2.to_path_buf());
            }
        }
    }

    #[cfg(unix)]
    {
        for base in &check_roots {
            for rel in &["app/bin/7zz", "output/rust/7zz", "bin/7zz"] {
                let p = base.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    #[cfg(windows)]
    {
        for fixed in &[
            r"C:\Program Files\7-Zip\7z.exe",
            r"C:\Program Files (x86)\7-Zip\7z.exe",
            r"C:\Program Files\PeaZip\res\bin\7z\7z.exe",
            r"C:\Program Files (x86)\PeaZip\res\bin\7z\7z.exe",
        ] {
            let p = Path::new(fixed);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
        for base in &check_roots {
            for rel in &[
                ".test-cache/tools/7zip-win/7z.exe",
                "app/bin/7z.exe",
                "output/rust/7zip-win/7z.exe",
            ] {
                let p = base.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    // 4. Search PATH
    #[cfg(unix)]
    let names = &["7zz", "7z", "7za"];
    #[cfg(windows)]
    let names = &["7z.exe", "7z", "7za.exe", "7zz.exe"];

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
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
    /// Pre-extraction safety violations collected from every `7z l -slt` block
    /// (including junk-filtered paths like `__MACOSX/` or `.DS_Store`).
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

/// Inspect archive contents using `7z l -slt -ba`.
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

    let mut first_meaningful: Option<&str> = None;
    for seg in raw_path.split(['/', '\\']) {
        if seg == ".." {
            return Err("parent directory traversal");
        }
        if !seg.is_empty() && seg != "." && first_meaningful.is_none() {
            first_meaningful = Some(seg);
        }
    }
    if let Some(first) = first_meaningful {
        let bytes = first.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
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
    let bytes = token.as_bytes();
    bytes.len() == 10
        && matches!(bytes[0], b'-' | b'd' | b'l' | b'c' | b'b' | b'p' | b's')
        && bytes[1..]
            .iter()
            .all(|b| matches!(b, b'r' | b'w' | b'x' | b's' | b'S' | b't' | b'T' | b'-'))
}

fn attributes_indicate_link_or_special(val: &str) -> Option<&'static str> {
    for token in val.split_whitespace() {
        if is_posix_mode_token(token) {
            match token.as_bytes()[0] {
                b'l' => return Some("symlink attribute"),
                b'c' | b'b' | b'p' | b's' => return Some("special file attribute"),
                _ => {}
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
        return match trimmed.as_bytes()[0] {
            b'l' => Some("symlink mode"),
            b'c' | b'b' | b'p' | b's' => Some("special file mode"),
            _ => None,
        };
    }
    let octal = trimmed.strip_prefix("0o").unwrap_or(trimmed);
    if !octal.is_empty() && octal.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        if let Ok(mode) = u32::from_str_radix(octal, 8) {
            match mode & 0o170000 {
                0o120000 => return Some("symlink mode"),
                0o020000 | 0o060000 | 0o010000 | 0o140000 => return Some("special file mode"),
                _ => {}
            }
        }
    }
    None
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

    // Parse technical blocks separated by blank lines
    let normalized_archive_name = archive_name.to_ascii_lowercase();
    let normalized_archive_path = archive_path.to_string_lossy().replace('\\', "/");
    let normalized_stdout = stdout_str.replace("\r\n", "\n");

    for block in normalized_stdout.split("\n\n") {
        let block = block.trim();
        if block.is_empty() {
            continue;
        }

        let mut raw_path = String::new();
        let mut path = String::new();
        let mut is_dir = false;
        let mut size = 0u64;
        let mut packed_size = 0u64;
        let mut modified = String::new();
        let mut encrypted = false;
        let mut is_archive_header_block = false;
        let mut has_entry_field = false;
        let mut unsafe_reason: Option<&'static str> = None;

        for line in block.lines() {
            let line = line.trim();
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                match key {
                    "Path" => {
                        raw_path = val.to_string();
                        path = val.replace('\\', "/");
                    }
                    "Folder" => {
                        is_dir = val == "+";
                        has_entry_field = true;
                    }
                    "Size" => size = val.parse().unwrap_or(0),
                    "Packed Size" => packed_size = val.parse().unwrap_or(0),
                    "Modified" => modified = val.to_string(),
                    "Encrypted" => encrypted = val == "+",
                    "Attributes" => {
                        has_entry_field = true;
                        if val.starts_with('D')
                            || val
                                .split_whitespace()
                                .any(|tok| is_posix_mode_token(tok) && tok.starts_with('d'))
                        {
                            is_dir = true;
                        }
                        if unsafe_reason.is_none() {
                            unsafe_reason = attributes_indicate_link_or_special(val);
                        }
                    }
                    "Mode" => {
                        has_entry_field = true;
                        if unsafe_reason.is_none() {
                            unsafe_reason = mode_indicates_link_or_special(val);
                        }
                    }
                    "Symbolic Link" if !val.is_empty() => {
                        has_entry_field = true;
                        unsafe_reason = Some("symbolic link");
                    }
                    "Hard Link" if !val.is_empty() => {
                        has_entry_field = true;
                        unsafe_reason = Some("hard link");
                    }
                    "Link" if !val.is_empty() => {
                        has_entry_field = true;
                        unsafe_reason = Some("link");
                    }
                    "Anti" if val == "+" => {
                        has_entry_field = true;
                        unsafe_reason = Some("anti-item");
                    }
                    "Type" | "Physical Size" => {
                        is_archive_header_block = true;
                    }
                    _ => {}
                }
            }
        }

        if path.is_empty() {
            continue;
        }

        // Skip archive self-header block if present (only genuine outer archive
        // metadata blocks — never a crafted member that matches the archive size).
        if unsafe_reason.is_none()
            && !has_entry_field
            && (is_archive_header_block || path.eq_ignore_ascii_case(&normalized_archive_path))
            && (is_archive_header_block || size == archive_size)
            && path.len() >= normalized_archive_name.len()
            && path.as_bytes()[path.len() - normalized_archive_name.len()..]
                .eq_ignore_ascii_case(normalized_archive_name.as_bytes())
        {
            continue;
        }

        // Record safety violations for EVERY member BEFORE junk filtering so a
        // malicious archive cannot smuggle traversal or symlinks inside
        // `__MACOSX/` or `.DS_Store`.
        if let Err(reason) = validate_archive_entry_path(&raw_path) {
            unsafe_entries.push(format!("{raw_path}: {reason}"));
        } else if let Some(reason) = unsafe_reason {
            unsafe_entries.push(format!("{raw_path}: {reason}"));
        }

        // Filter macOS and Windows junk files from UI listing
        if path.starts_with("__MACOSX/")
            || path == "__MACOSX"
            || path.ends_with(".DS_Store")
            || path.ends_with("Thumbs.db")
            || path.ends_with("desktop.ini")
        {
            continue;
        }

        if path.ends_with('/') {
            is_dir = true;
        }

        if encrypted {
            any_encrypted = true;
        }

        let fname = path.rsplit('/').next().unwrap_or(&path);
        let mtype = if is_dir {
            None
        } else {
            media_type_for_file(fname).map(|s| s.to_string())
        };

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
    let file_meta = std::fs::metadata(archive_path)
        .with_context(|| format!("stat archive: {}", archive_path.display()))?;
    let archive_size = file_meta.len();
    let archive_name = archive_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "archive".to_string());

    let mut cmd = Command::new(bin);
    cmd.arg("l").arg("-slt").arg("-ba").arg("-bsp0").arg("-bd");
    if let Some(pwd) = password.filter(|p| !p.is_empty()) {
        cmd.arg(format!("-p{pwd}"));
    } else {
        cmd.arg("-p");
    }
    cmd.arg("--");
    cmd.arg(archive_path);

    let _slot = SevenZSlotGuard::acquire_blocking()?;
    let output = run_command_output_with_timeout(
        &mut cmd,
        timeout,
        SEVENZ_INSPECT_MAX_STDOUT_BYTES,
        SEVENZ_MAX_STDERR_BYTES,
        "7z inspect command",
    )?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);

    // Detect header encryption or wrong password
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

fn now_unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn record_artist_archive_password(conn: &rusqlite::Connection, artist_id: i64, password: &str) {
    let pwd = password.trim();
    if artist_id <= 0 || pwd.is_empty() || pwd.len() > 128 {
        return;
    }
    let _ = ensure_archive_password_schema(conn);
    let now = now_unix_secs();
    let _ = conn.execute(
        "INSERT INTO artist_archive_passwords (artist_id, password, hit_count, last_used_at)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(artist_id, password) DO UPDATE SET
            hit_count = hit_count + 1,
            last_used_at = excluded.last_used_at",
        rusqlite::params![artist_id, pwd, now],
    );
}

/// Seed a candidate password discovered from post text or creator announcements
/// without inflating `hit_count` of proven archive passwords.
pub fn seed_artist_archive_password(
    conn: &rusqlite::Connection,
    artist_id: i64,
    password: &str,
) -> bool {
    let pwd = password.trim();
    if artist_id <= 0 || pwd.is_empty() || pwd.len() > 128 {
        return false;
    }
    if ensure_archive_password_schema(conn).is_err() {
        return false;
    }
    let now = now_unix_secs();
    conn.execute(
        "INSERT INTO artist_archive_passwords (artist_id, password, hit_count, last_used_at)
         VALUES (?1, ?2, 0, ?3)
         ON CONFLICT(artist_id, password) DO NOTHING",
        rusqlite::params![artist_id, pwd, now],
    )
    .is_ok_and(|changed| changed > 0)
}

/// Manually save a password into the artist's library (sets `hit_count >= 1`).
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
    ensure_archive_password_schema(conn)?;
    let now = now_unix_secs();
    conn.execute(
        "INSERT INTO artist_archive_passwords (artist_id, password, hit_count, last_used_at)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(artist_id, password) DO UPDATE SET
            hit_count = MAX(artist_archive_passwords.hit_count, 1),
            last_used_at = excluded.last_used_at",
        rusqlite::params![artist_id, pwd, now],
    )?;
    let row = conn.query_row(
        "SELECT password, hit_count, last_used_at
         FROM artist_archive_passwords
         WHERE artist_id = ?1 AND password = ?2",
        rusqlite::params![artist_id, pwd],
        |r| {
            Ok(ArtistArchivePasswordRow {
                password: r.get(0)?,
                hit_count: r.get(1)?,
                last_used_at: r.get(2)?,
            })
        },
    )?;
    Ok(row)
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
    let deleted = conn.execute(
        "DELETE FROM artist_archive_passwords WHERE artist_id = ?1 AND password = ?2",
        rusqlite::params![artist_id, pwd],
    )?;
    Ok(deleted > 0)
}

/// List saved archive passwords for an artist, ranked by `hit_count DESC, last_used_at DESC`.
pub fn list_artist_archive_passwords(
    conn: &rusqlite::Connection,
    artist_id: i64,
) -> Result<Vec<ArtistArchivePasswordRow>> {
    if artist_id <= 0 {
        return Ok(Vec::new());
    }
    let table_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'artist_archive_passwords')",
        [],
        |r| r.get(0),
    )?;
    if !table_exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT password, hit_count, last_used_at
         FROM artist_archive_passwords
         WHERE artist_id = ?1
         ORDER BY hit_count DESC, last_used_at DESC
         LIMIT 50",
    )?;
    let rows = stmt
        .query_map([artist_id], |r| {
            Ok(ArtistArchivePasswordRow {
                password: r.get(0)?,
                hit_count: r.get(1)?,
                last_used_at: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn lookup_artist_id_for_archive(
    conn: &rusqlite::Connection,
    archive_path: &Path,
) -> Option<i64> {
    let raw = archive_path.to_string_lossy().to_string();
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
           AND (
             replace(path, '\\', '/') = ?1
             OR substr(?1, 1, length(replace(path, '\\', '/')) + 1)
                = replace(path, '\\', '/') || '/'
           )
         ORDER BY length(path) DESC
         LIMIT 1",
        [&norm],
        |r| r.get::<_, i64>(0),
    )
    .ok()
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
        if trimmed.is_empty() || trimmed.len() > 64 || out.len() >= 16 {
            return;
        }
        if !out.iter().any(|existing| existing == trimmed) {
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

    if let Some(parent_dir) = archive_path.parent() {
        if let Ok(read_dir) = std::fs::read_dir(parent_dir) {
            let mut txt_files: Vec<PathBuf> = read_dir
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
                })
                .take(16)
                .collect();
            txt_files.sort();
            for txt_path in txt_files {
                use std::io::Read;
                let Ok(mut f) = std::fs::File::open(&txt_path) else {
                    continue;
                };
                let mut buf = Vec::with_capacity(4096);
                if std::io::Read::take(&mut f, 16_384)
                    .read_to_end(&mut buf)
                    .is_err()
                {
                    continue;
                }
                let content = String::from_utf8_lossy(&buf);
                let mut matched_in_file = false;
                for caps in labeled_re.captures_iter(&content) {
                    if let Some(m) = caps.get(1) {
                        push_unique(m.as_str());
                        matched_in_file = true;
                    }
                }
                let non_empty_lines: Vec<&str> = content
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                let fname_lower = txt_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_pwd_named = fname_lower.contains("密码")
                    || fname_lower.contains("pass")
                    || fname_lower.contains("pwd")
                    || fname_lower.contains("pw");
                if non_empty_lines.len() == 1 {
                    let single = non_empty_lines[0].trim_start_matches('\u{feff}').trim();
                    if !single.is_empty()
                        && single.len() <= 64
                        && !single.contains(char::is_whitespace)
                        && !single.starts_with("http://")
                        && !single.starts_with("https://")
                    {
                        push_unique(single);
                    }
                } else if !matched_in_file && is_pwd_named {
                    for line in non_empty_lines.into_iter().take(4) {
                        let clean = line.trim_start_matches('\u{feff}').trim();
                        if !clean.is_empty()
                            && clean.len() <= 64
                            && !clean.contains(char::is_whitespace)
                            && !clean.starts_with("http://")
                            && !clean.starts_with("https://")
                        {
                            push_unique(clean);
                        }
                    }
                }
            }
        }
    }

    if let (Some(c), Some(aid)) = (conn, artist_id) {
        if let Ok(mut stmt) = c.prepare(
            "SELECT password FROM artist_archive_passwords
             WHERE artist_id = ?1
             ORDER BY hit_count DESC, last_used_at DESC
             LIMIT 12",
        ) {
            if let Ok(rows) = stmt.query_map([aid], |r| r.get::<_, String>(0)) {
                for pwd in rows.flatten() {
                    push_unique(&pwd);
                }
            }
        }
        if let Ok(mut stmt) = c.prepare(
            "SELECT passcode FROM artist_link_occurrences
             WHERE artist_id = ?1 AND passcode != ''
             ORDER BY id DESC
             LIMIT 8",
        ) {
            if let Ok(rows) = stmt.query_map([aid], |r| r.get::<_, String>(0)) {
                for code in rows.flatten() {
                    push_unique(&code);
                }
            }
        }
        if let Ok(mut stmt) = c.prepare(
            "SELECT kp.content
             FROM kemono_posts kp
             JOIN kemono_subscriptions ks ON ks.id = kp.subscription_id
             WHERE ks.artist_id = ?1
               AND kp.content IS NOT NULL
               AND kp.content != ''
             ORDER BY kp.id DESC
             LIMIT 30",
        ) {
            if let Ok(rows) = stmt.query_map([aid], |r| r.get::<_, String>(0)) {
                for content in rows.flatten() {
                    for pwd in crate::pawchive::extract_archive_passwords(&content) {
                        push_unique(&pwd);
                    }
                }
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
    let target_entry = entries
        .iter()
        .filter(|e| !e.is_dir && e.encrypted && e.size <= 64 * 1024 * 1024)
        .min_by_key(|e| e.packed_size.max(e.size))
        .or_else(|| {
            entries
                .iter()
                .filter(|e| !e.is_dir && e.size <= 64 * 1024 * 1024)
                .min_by_key(|e| e.packed_size.max(e.size))
        });

    let mut cmd = Command::new(bin);
    cmd.arg("t")
        .arg("-bsp0")
        .arg("-bd")
        .arg(format!("-p{password}"))
        .arg("--")
        .arg(archive_path);
    if let Some(entry) = target_entry {
        if !entry.path.starts_with('@') && !entry.path.chars().any(|c| matches!(c, '*' | '?')) {
            cmd.arg(&entry.path);
        }
    }
    let Ok(_slot) = SevenZSlotGuard::acquire_blocking() else {
        return false;
    };
    run_command_output_with_timeout(
        &mut cmd,
        timeout,
        SEVENZ_VERIFY_MAX_STDOUT_BYTES,
        SEVENZ_MAX_STDERR_BYTES,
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

    if let Some(pwd) = explicit_pwd {
        if !res.header_encrypted
            && (!res.is_encrypted
                || verify_archive_password_entry_with_bin(
                    bin,
                    archive_path,
                    &res.entries,
                    pwd,
                    verify_timeout,
                ))
        {
            res.matched_password = Some(pwd.to_string());
        }
        return Ok(res);
    }

    if !res.is_encrypted || candidates.is_empty() {
        return Ok(res);
    }

    if res.header_encrypted {
        for cand in candidates {
            if let Ok(mut trial) =
                inspect_archive_with_bin(bin, archive_path, Some(cand), inspect_timeout)
            {
                if !trial.header_encrypted {
                    let data_ok = !trial.entries.iter().any(|e| e.encrypted)
                        || verify_archive_password_entry_with_bin(
                            bin,
                            archive_path,
                            &trial.entries,
                            cand,
                            verify_timeout,
                        );
                    if data_ok {
                        trial.matched_password = Some(cand.clone());
                        trial.candidate_passwords = candidates.to_vec();
                        return Ok(trial);
                    }
                }
            }
        }
    } else {
        for cand in candidates {
            if verify_archive_password_entry_with_bin(
                bin,
                archive_path,
                &res.entries,
                cand,
                verify_timeout,
            ) {
                res.matched_password = Some(cand.clone());
                break;
            }
        }
    }

    Ok(res)
}

/// Stream a single file from inside an archive using `7z e -so`.
pub fn stream_archive_entry(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let clean_entry = entry_path.replace('\\', "/");
    // `*` and `?` are wildcards to the 7z include pattern, so an entry named
    // with them (legal inside a zip) would stream every matching entry
    // concatenated instead of the one requested. Leading `@` is interpreted by
    // 7-Zip as an `@listfile` argument even after `--`, so reject it as well.
    let has_glob = clean_entry.chars().any(|c| matches!(c, '*' | '?'));
    let has_traversal = has_glob
        || clean_entry.is_empty()
        || clean_entry.contains('\0')
        || clean_entry.starts_with('/')
        || clean_entry.starts_with('@')
        || clean_entry.contains(':')
        || Path::new(&clean_entry).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        });
    if has_traversal {
        bail!("invalid entry path");
    }

    let bin = find_7z_binary()?;
    let mut cmd = Command::new(&bin);
    cmd.arg("e")
        .arg("-so")
        .arg("-bsp0")
        .arg("-bd")
        .arg("-mmt=on");
    if let Some(pwd) = password.filter(|p| !p.is_empty()) {
        cmd.arg(format!("-p{pwd}"));
    } else {
        cmd.arg("-p");
    }
    cmd.arg("--");
    cmd.arg(archive_path);
    cmd.arg(&clean_entry);

    let _slot = SevenZSlotGuard::acquire_blocking()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("execute 7z single-entry extraction")?;

    // Take both pipes before spawning either thread so a missing pipe cannot
    // leave a spawned thread dangling or an unreaped child behind.
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("missing child stdio pipe");
    };

    // Drain stderr on a thread from the start: reading it only after the
    // stdout loop deadlocked whenever a chatty 7z filled the pipe while we
    // were still waiting for stdout to reach EOF.
    let stderr_drain =
        std::thread::spawn(move || read_bounded_and_drain(stderr_pipe, SEVENZ_MAX_STDERR_BYTES));

    let max_preview_bytes: u64 = 50 * 1024 * 1024;
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let stdout_drain = std::thread::spawn(move || {
        let mut stdout = stdout_pipe;
        let mut buffer = Vec::new();
        let mut limited = std::io::Read::take(&mut stdout, max_preview_bytes + 1);
        let read_res = std::io::Read::read_to_end(&mut limited, &mut buffer);
        let _ = stdout_tx.send((buffer, read_res));
    });

    let deadline = Instant::now() + SEVENZ_STREAM_TIMEOUT;
    let buffer = match stdout_rx.recv_timeout(SEVENZ_STREAM_TIMEOUT) {
        Ok((buffer, Ok(_))) => {
            if buffer.len() > max_preview_bytes as usize {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_drain.join();
                let _ = stderr_drain.join();
                bail!("entry exceeds 50MB in-memory preview limit");
            }
            buffer
        }
        Ok((_, Err(err))) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            return Err(err).context("read 7z entry stream");
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            bail!(
                "7z single-entry extraction timed out after {}s",
                SEVENZ_STREAM_TIMEOUT.as_secs()
            );
        }
    };

    let status = match wait_child_until(&mut child, deadline) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            bail!(
                "7z single-entry extraction timed out after {}s",
                SEVENZ_STREAM_TIMEOUT.as_secs()
            );
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_drain.join();
            let _ = stderr_drain.join();
            return Err(err).context("wait for 7z extraction");
        }
    };

    let _ = stdout_drain.join();
    let stderr_result = stderr_drain.join();
    let exit_code = status.code();
    // 7-Zip documents its exit codes: 0 success, 1 warning (the stream is
    // still complete, e.g. "There are data after the end of archive"), 2
    // fatal error, 7 command line, 8 out of memory, 255 user stopped. A
    // warning is served; every other non-zero code fails the request, and an
    // empty body after a non-zero one is never a real file (an empty entry
    // exits 0). Deciding from stderr wording instead served a partial body —
    // under a one-hour cache header — whenever a fatal message used text this
    // code did not list.
    if !matches!(exit_code, Some(0) | Some(1)) || (buffer.is_empty() && exit_code != Some(0)) {
        let stderr = stderr_result
            .ok()
            .and_then(|read| read.ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let code = exit_code
            .map(|value| value.to_string())
            .unwrap_or_else(|| "none".to_string());
        bail!("failed to stream entry (7z exit {code}): {stderr}");
    }

    Ok(buffer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractOptions {
    pub item_id: Option<i64>,
    pub file_path: Option<String>,
    pub password: Option<String>,
    pub target_mode: String, // "current_folder" or "new_folder"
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

/// Discover all volumes belonging to `archive_path` and verify multi-volume completeness
/// before extraction starts.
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

    let part_re = PART_RE
        .get_or_init(|| regex::Regex::new(r"(?i)^(.+?)\.part0*(\d+)\.(rar|zip|7z)$").unwrap());
    if let Some(caps) = part_re.captures(file_name) {
        let prefix = caps[1].to_ascii_lowercase();
        let vol_num: usize = caps[2].parse().unwrap_or(0);
        let ext = caps[3].to_ascii_lowercase();
        if vol_num != 1 {
            bail!("请从第 1 卷开始解压: {file_name}");
        }
        let mut numbered: std::collections::BTreeMap<usize, PathBuf> =
            std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(parent_dir)?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(ename) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(ecaps) = part_re.captures(ename) {
                if ecaps[1].to_ascii_lowercase() == prefix && ecaps[3].to_ascii_lowercase() == ext {
                    if let Ok(n) = ecaps[2].parse::<usize>() {
                        if n >= 1 {
                            numbered.insert(n, p);
                        }
                    }
                }
            }
        }
        let max_vol = numbered.keys().copied().max().unwrap_or(1);
        let mut vols = Vec::with_capacity(numbered.len());
        for idx in 1..=max_vol {
            let Some(p) = numbered.remove(&idx) else {
                bail!("分卷压缩包缺失第 {idx} 卷");
            };
            vols.push(p);
        }
        verify_volume_sizes_and_headers(&vols, &ext, true)?;
        return Ok(vols);
    }

    let split_re = SPLIT_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^(.+?\.(7z|zip|rar|tar|gz|bz2|xz))\.(\d{3,4})$").unwrap()
    });
    if let Some(caps) = split_re.captures(file_name) {
        let prefix = caps[1].to_ascii_lowercase();
        let inner_ext = caps[2].to_ascii_lowercase();
        let digits_str = &caps[3];
        let vol_num: usize = digits_str.parse().unwrap_or(0);
        if vol_num != 1 {
            bail!("请从第 1 卷开始解压: {file_name}");
        }
        let mut numbered: std::collections::BTreeMap<usize, PathBuf> =
            std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(parent_dir)?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(ename) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(ecaps) = split_re.captures(ename) {
                if ecaps[1].to_ascii_lowercase() == prefix {
                    if let Ok(n) = ecaps[3].parse::<usize>() {
                        if n >= 1 {
                            numbered.insert(n, p);
                        }
                    }
                }
            }
        }
        let max_vol = numbered.keys().copied().max().unwrap_or(1);
        let mut vols = Vec::with_capacity(numbered.len());
        for idx in 1..=max_vol {
            let Some(p) = numbered.remove(&idx) else {
                bail!("分卷压缩包缺失第 {idx} 卷");
            };
            vols.push(p);
        }
        verify_volume_sizes_and_headers(&vols, &inner_ext, true)?;
        return Ok(vols);
    }

    let lower_name = file_name.to_ascii_lowercase();
    if lower_name.ends_with(".zip") {
        let stem = &lower_name[..lower_name.len() - 4];
        let mut numbered: std::collections::BTreeMap<usize, PathBuf> =
            std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(parent_dir)?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(ename) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let elower = ename.to_ascii_lowercase();
            if let Some(rest) = elower.strip_prefix(stem).and_then(|s| s.strip_prefix(".z")) {
                if rest.len() >= 2 && rest.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = rest.parse::<usize>() {
                        if n >= 1 {
                            numbered.insert(n, p);
                        }
                    }
                }
            }
        }
        if !numbered.is_empty() {
            let max_vol = numbered.keys().copied().max().unwrap_or(1);
            let mut vols = Vec::with_capacity(numbered.len().saturating_add(1));
            for idx in 1..=max_vol {
                let Some(p) = numbered.remove(&idx) else {
                    bail!("ZIP 分卷压缩包缺失 .z{idx:02} 分卷");
                };
                vols.push(p);
            }
            vols.push(archive_path.to_path_buf());
            verify_multivol_zip_eocd(archive_path, max_vol)?;
            return Ok(vols);
        }
        verify_multivol_zip_eocd(archive_path, 0)?;
    } else if lower_name.ends_with(".rar") {
        let stem = &lower_name[..lower_name.len() - 4];
        let mut numbered: std::collections::BTreeMap<usize, PathBuf> =
            std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(parent_dir)?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(ename) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let elower = ename.to_ascii_lowercase();
            if let Some(rest) = elower.strip_prefix(stem).and_then(|s| s.strip_prefix('.')) {
                let bytes = rest.as_bytes();
                if bytes.len() == 3
                    && matches!(bytes[0], b'r' | b's' | b't')
                    && bytes[1].is_ascii_digit()
                    && bytes[2].is_ascii_digit()
                {
                    let num: usize = std::str::from_utf8(&bytes[1..])
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                    let seq = ((bytes[0] - b'r') as usize) * 100 + num + 1;
                    numbered.insert(seq, p);
                }
            }
        }
        if !numbered.is_empty() {
            let max_vol = numbered.keys().copied().max().unwrap_or(1);
            let mut vols = Vec::with_capacity(numbered.len().saturating_add(1));
            vols.push(archive_path.to_path_buf());
            for idx in 1..=max_vol {
                let Some(p) = numbered.remove(&idx) else {
                    bail!("RAR 分卷压缩包缺失分卷 #{idx}");
                };
                vols.push(p);
            }
            return Ok(vols);
        }
    }

    Ok(vec![archive_path.to_path_buf()])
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
        if let Some(&last) = sizes.last() {
            if last > first {
                bail!(
                    "末尾分卷大小异常 ({last} > 首分卷 {first} 字节): {}",
                    vols.last().unwrap().display()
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
        use std::io::Read;
        let mut f = std::fs::File::open(&vols[0])?;
        let mut hdr = [0u8; 32];
        if f.read(&mut hdr)? == 32 && &hdr[0..6] == b"7z\xbc\xaf\x27\x1c" {
            let next_offset = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
            let next_size = u64::from_le_bytes(hdr[20..28].try_into().unwrap());
            let expected_total = 32u64.saturating_add(next_offset).saturating_add(next_size);
            let actual_total: u64 = sizes.iter().sum();
            if expected_total > actual_total {
                bail!("7z 分卷包不完整，缺少末尾分卷 (预期 {expected_total} 字节，实际 {actual_total} 字节)");
            }
        }
    }
    Ok(())
}

fn verify_multivol_zip_eocd(zip_path: &Path, z_count: usize) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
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

const SEVENZ_AES_METHOD_ID: [u8; 4] = [0x06, 0xF1, 0x07, 0x01];

type SevenzEncryptedCacheMap = std::collections::HashMap<(String, i64, u64), bool>;

static SEVENZ_ENCRYPTED_CACHE: OnceLock<std::sync::Mutex<SevenzEncryptedCacheMap>> =
    OnceLock::new();

/// Returns `true` if the archive item should be included in batch extraction
/// (`解压全部压缩包` / `解压所选`):
/// - Secondary multi-volume parts (`.part2.rar`, `.7z.002`, `.z01`, etc.) are excluded.
/// - Non-`.7z` primary archives (`.zip`, `.rar`, `.tar`, `.gz`, `.bz2`, `.xz`, etc.) are included.
/// - Primary `.7z` archives (`.7z`, `.7z.001`, `.part1.7z`) are included ONLY when password-protected
///   (encrypted); unencrypted `.7z` cold-storage archives (such as compressed `.psd` sources) are excluded.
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
    roots: Option<&crate::media_roots::MediaRoots>,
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
    roots: Option<&crate::media_roots::MediaRoots>,
) -> bool {
    let key = (file_path.to_string(), file_size, file_mtime.to_bits());
    let cache = SEVENZ_ENCRYPTED_CACHE
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::with_capacity(1024)));
    if let Ok(guard) = cache.lock() {
        if let Some(&cached) = guard.get(&key) {
            return cached;
        }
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
            .filter(|mapped| mapped.is_file())
            .or_else(|| crate::media_serve::resolve_allowed_path(file_path, roots).ok())
    };
    let detected = resolved.as_deref().and_then(is_7z_archive_encrypted_inner);
    // Only cache conclusive `Some(bool)` results. `None` indicates an incomplete
    // multi-volume archive (e.g. `.7z.002+` not yet on disk) or a transient I/O
    // failure, which must not poison `.7z.001`'s cache key with `false`.
    if let Some(encrypted) = detected {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 32_768 {
                guard.clear();
            }
            guard.insert(key, encrypted);
        }
        return encrypted;
    }
    false
}

/// Fast binary header check for whether a `.7z` archive (single or multi-volume)
/// is password-protected (`7zAES` coder `[0x06, 0xF1, 0x07, 0x01]`).
pub fn is_7z_archive_encrypted(archive_path: &Path) -> bool {
    is_7z_archive_encrypted_inner(archive_path).unwrap_or(false)
}

fn is_7z_archive_encrypted_inner(archive_path: &Path) -> Option<bool> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(archive_path).ok()?;
    let mut hdr = [0u8; 32];
    if f.read(&mut hdr).ok() != Some(32) || &hdr[0..6] != b"7z\xbc\xaf\x27\x1c" {
        return Some(false);
    }
    let next_offset = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    let next_size = u64::from_le_bytes(hdr[20..28].try_into().unwrap());
    if next_size == 0 || next_size > 16 * 1024 * 1024 {
        return Some(false);
    }

    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let nh_abs_start = 32u64.saturating_add(next_offset);

    if nh_abs_start.saturating_add(next_size) <= file_len {
        let mut next_header = vec![0u8; next_size as usize];
        if f.seek(SeekFrom::Start(nh_abs_start)).is_err() || f.read_exact(&mut next_header).is_err()
        {
            return None;
        }
        return Some(check_7z_next_header_encrypted(
            &mut f,
            nh_abs_start,
            next_offset,
            &next_header,
            archive_path,
        ));
    }

    // Multi-volume `.7z`: NextHeader lives at the end of the last volume.
    // Return `None` when companion volumes are not yet complete so the cache
    // does not poison `.7z.001` with `false` while `.7z.002..` are still arriving.
    let vols = collect_archive_volumes(archive_path).ok()?;
    let last_vol = vols.last()?;
    let mut lf = std::fs::File::open(last_vol).ok()?;
    let last_len = lf.metadata().map(|m| m.len()).unwrap_or(0);
    if last_len >= next_size {
        let nh_local_start = last_len - next_size;
        let mut next_header = vec![0u8; next_size as usize];
        if lf.seek(SeekFrom::Start(nh_local_start)).is_ok()
            && lf.read_exact(&mut next_header).is_ok()
        {
            return Some(check_7z_next_header_encrypted(
                &mut lf,
                nh_local_start,
                next_offset,
                &next_header,
                archive_path,
            ));
        }
    }

    // NextHeader straddles volume boundary: fall back to 7z inspection.
    inspect_archive(archive_path, None)
        .map(|res| res.is_encrypted)
        .ok()
}

fn check_7z_next_header_encrypted(
    file: &mut std::fs::File,
    nh_file_offset: u64,
    next_offset: u64,
    next_header: &[u8],
    archive_path: &Path,
) -> bool {
    use std::io::{Read, Seek, SeekFrom};

    // 1. Direct match for 7zAES coder ID (06 F1 07 01):
    //    Covers all `-mhe=on` encrypted 7z archives and uncompressed-header `-mhe=off` archives.
    if next_header
        .windows(SEVENZ_AES_METHOD_ID.len())
        .any(|w| w == SEVENZ_AES_METHOD_ID)
    {
        return true;
    }

    // 2. Uncompressed header (`kHeader = 0x01`) without `7zAES`: guaranteed unencrypted.
    if next_header.first() == Some(&0x01) {
        return false;
    }

    // 3. Compressed header (`kEncodedHeader = 0x17`) without `7zAES` in outer stream:
    //    Decompress up to 8192 bytes of the inner `Header` stream using LZMA1 to check
    //    whether the data stream uses `7zAES` (`-mhe=off` on multi-file archives).
    if next_header.len() >= 12 && next_header[0] == 0x17 && next_header[1] == 0x06 {
        if let Some((pack_pos, _)) = read_7z_varint(&next_header[2..]) {
            if let Some(lzma_idx) = next_header
                .windows(4)
                .position(|w| w == [0x03, 0x01, 0x01, 0x05])
            {
                if lzma_idx + 9 <= next_header.len() && next_offset >= pack_pos {
                    let props = &next_header[lzma_idx + 4..lzma_idx + 9];
                    let delta_before_nh = next_offset - pack_pos;
                    if nh_file_offset >= delta_before_nh {
                        let packed_file_offset = nh_file_offset - delta_before_nh;
                        let read_len = delta_before_nh.min(32_768) as usize;
                        let mut packed = vec![0u8; read_len];
                        if file.seek(SeekFrom::Start(packed_file_offset)).is_ok()
                            && file.read_exact(&mut packed).is_ok()
                        {
                            if let Some(decoded) = lzma1_decompress_prefix(props, &packed, 8192) {
                                if decoded.first() == Some(&0x01) {
                                    return decoded
                                        .windows(SEVENZ_AES_METHOD_ID.len())
                                        .any(|w| w == SEVENZ_AES_METHOD_ID);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback for exotic header codecs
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
        let val = u64::from_le_bytes(buf[1..9].try_into().ok()?);
        return Some((val, 9));
    }
    let high = (first & ((1u8 << (8 - mask_bits)) - 1)) as u64;
    let mut low = 0u64;
    for i in 0..mask_bits {
        low |= (buf[1 + i] as u64) << (8 * i);
    }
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
    fn bit(&mut self, idx: usize) -> usize {
        if self.rng < 0x0100_0000 {
            self.rng <<= 8;
            self.code = (self.code << 8) | (*self.src.get(self.pos).unwrap_or(&0) as u32);
            self.pos += 1;
        }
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
        let mut m = 1usize;
        for _ in 0..bits {
            let b = self.bit(base + m);
            m = (m << 1) | b;
        }
        m - (1usize << bits)
    }

    fn rev_tree(&mut self, base: usize, bits: usize) -> usize {
        let mut m = 1usize;
        let mut res = 0usize;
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
            if self.rng < 0x0100_0000 {
                self.rng <<= 8;
                self.code = (self.code << 8) | (*self.src.get(self.pos).unwrap_or(&0) as u32);
                self.pos += 1;
            }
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
    if props.len() < 5 || src.len() < 5 {
        return None;
    }
    let mut d = props[0] as usize;
    if d >= 9 * 5 * 5 {
        return None;
    }
    let lc = d % 9;
    d /= 9;
    let lp = d % 5;
    let pb = d / 5;

    let mut dec = LzmaRangeDecoder {
        src,
        pos: 5,
        rng: 0xFFFF_FFFF,
        code: ((src[1] as u32) << 24)
            | ((src[2] as u32) << 16)
            | ((src[3] as u32) << 8)
            | (src[4] as u32),
        probs: vec![1024u16; 1846 + (768 << (lc + lp))],
    };

    let mut out = Vec::with_capacity(out_limit);
    let mut state = 0usize;
    let mut rep0 = 1usize;
    let mut rep1 = 1usize;
    let mut rep2 = 1usize;
    let mut rep3 = 1usize;
    let pos_mask = (1usize << pb) - 1;
    let lp_mask = (1usize << lp) - 1;

    while out.len() < out_limit && dec.pos <= src.len() + 5 {
        let pos_state = out.len() & pos_mask;
        if dec.bit((state << 4) + pos_state) == 0 {
            let prev_byte = *out.last().unwrap_or(&0) as usize;
            let lit_state = ((out.len() & lp_mask) << lc) + (prev_byte >> (8 - lc));
            let lit_base = 1846 + 768 * lit_state;
            let mut sym = 1usize;
            if state >= 7 {
                let mut match_byte = if out.len() >= rep0 {
                    out[out.len() - rep0] as usize
                } else {
                    0
                };
                while sym < 0x100 {
                    let match_bit = (match_byte >> 7) & 1;
                    match_byte = (match_byte << 1) & 0xFF;
                    let b = dec.bit(lit_base + ((1 + match_bit) << 8) + sym);
                    sym = (sym << 1) | b;
                    if match_bit != b {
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
            let length: usize;
            if dec.bit(192 + state) == 1 {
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
                            let d3 = rep3;
                            rep3 = rep2;
                            d3
                        };
                        rep2 = rep1;
                        d
                    };
                    rep1 = rep0;
                    rep0 = dist;
                }
                length = dec.decode_len(1332, pos_state) + 2;
                state = if state < 7 { 8 } else { 11 };
            } else {
                rep3 = rep2;
                rep2 = rep1;
                rep1 = rep0;
                length = dec.decode_len(818, pos_state) + 2;
                state = if state < 7 { 7 } else { 10 };
                let len_state = if length - 2 < 4 { length - 2 } else { 3 };
                let pos_slot = dec.tree(432 + (len_state << 6), 6);
                let dist = if pos_slot >= 4 {
                    let num_direct = (pos_slot >> 1) - 1;
                    let mut d = (2 | (pos_slot & 1)) << num_direct;
                    if pos_slot < 14 {
                        d += dec.rev_tree(688 + d - pos_slot - 1, num_direct);
                    } else {
                        d += dec.direct_bits(num_direct - 4) << 4;
                        d += dec.rev_tree(802, 4);
                    }
                    d
                } else {
                    pos_slot
                };
                if dist == 0xFFFF_FFFF {
                    break;
                }
                rep0 = dist.saturating_add(1);
            }
            for _ in 0..length {
                if out.len() >= out_limit {
                    break;
                }
                let Some(&b) = out.get(out.len().wrapping_sub(rep0)) else {
                    return if out.is_empty() { None } else { Some(out) };
                };
                out.push(b);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub struct PreparedExtractResult {
    pub response: ExtractResponse,
    pub all_volumes: Vec<PathBuf>,
}

/// Pure filesystem/7z extraction without holding any SQLite connection.
///
/// Callers with a `DbPool` fetch `candidate_passwords` beforehand, drop their
/// pooled connection, run this function, then re-acquire a connection to record
/// a matched password or recycle source volumes.
pub fn extract_archive_prepared(
    roots: &MediaRoots,
    archive_path: &Path,
    password: Option<&str>,
    candidate_passwords: &[String],
    target_mode: &str,
    custom_folder_name: Option<&str>,
) -> Result<PreparedExtractResult> {
    let bin = find_7z_binary()?;
    extract_archive_with_limits(
        roots,
        archive_path,
        password,
        candidate_passwords,
        target_mode,
        custom_folder_name,
        &bin,
        SEVENZ_EXTRACT_TIMEOUT,
        max_extract_uncompressed_bytes(),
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
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(&stem);
        // Sanitize folder name
        let safe_name: String = folder_name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                other => other,
            })
            .collect();
        let trimmed = safe_name.trim().trim_matches('.');
        let final_name = if trimmed.is_empty() {
            "unpacked"
        } else {
            trimmed
        };
        parent_dir.join(final_name)
    } else {
        parent_dir.to_path_buf()
    };

    if !path_under_authorized_roots(&final_target_dir, roots) {
        bail!("target directory is outside authorized media roots");
    }

    let explicit_pwd = password.map(str::trim).filter(|p| !p.is_empty());

    // Bounded pre-extract inspection unlocks encrypted headers/candidates via
    // lightweight `7z l` / single-entry `7z t` and rejects oversized declared
    // uncompressed payloads before creating staging dirs or running `7z x`.
    let inspect_timeout = SEVENZ_INSPECT_TIMEOUT.min(extract_timeout);
    let verify_timeout = SEVENZ_VERIFY_TIMEOUT.min(extract_timeout);
    let inspection = match inspect_archive_with_bin_and_candidates(
        bin,
        archive_path,
        explicit_pwd,
        candidate_passwords,
        inspect_timeout,
        verify_timeout,
    ) {
        Ok(res) => res,
        Err(err) => {
            let msg = err.to_string();
            let lower_err = msg.to_ascii_lowercase();
            if lower_err.contains("missing volume")
                || lower_err.contains("unavailable data")
                || lower_err.contains("unexpected end of archive")
            {
                bail!("分卷压缩包不完整或缺失分卷: {msg}");
            }
            return Err(err);
        }
    };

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

    // Create staging directory inside parent_dir to ensure same filesystem (fast atomic moves)
    let staging_name = format!(".extracting_{}", uuid::Uuid::new_v4().simple());
    let staging_dir = parent_dir.join(&staging_name);
    std::fs::create_dir_all(&staging_dir)
        .with_context(|| format!("create staging dir: {}", staging_dir.display()))?;

    let effective_pwd = inspection.matched_password.as_deref().or(explicit_pwd);
    let matched_password = if inspection.is_encrypted {
        inspection
            .matched_password
            .clone()
            .or_else(|| explicit_pwd.map(str::to_string))
    } else {
        None
    };

    let output = {
        let _slot = match SevenZSlotGuard::acquire_blocking() {
            Ok(slot) => slot,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(err);
            }
        };
        let mut cmd = Command::new(bin);
        cmd.arg("x")
            .arg("-y")
            .arg("-bso0")
            .arg("-bsp0")
            .arg("-bd")
            .arg("-mmt=on");
        if let Some(pwd) = effective_pwd.filter(|p| !p.is_empty()) {
            cmd.arg(format!("-p{pwd}"));
        } else {
            cmd.arg("-p");
        }
        cmd.arg(format!("-o{}", staging_dir.display()));
        cmd.arg("--");
        cmd.arg(archive_path);
        run_command_output_with_timeout(
            &mut cmd,
            extract_timeout,
            SEVENZ_EXTRACT_MAX_STDOUT_BYTES,
            SEVENZ_MAX_STDERR_BYTES,
            "7z extract command",
        )
    };

    let output = match output {
        Ok(out) => out,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
    };

    let is_pwd_err = |stderr_str: &str| -> bool {
        stderr_str.contains("Wrong password")
            || stderr_str.contains("Enter password")
            || stderr_str.contains("Cannot open encrypted archive")
            || stderr_str.contains("Data Error in encrypted file")
    };

    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        if is_pwd_err(&stderr_str) {
            bail!("解压密码错误");
        }
        let lower_err = stderr_str.to_ascii_lowercase();
        if lower_err.contains("missing volume")
            || lower_err.contains("unavailable data")
            || lower_err.contains("unexpected end of archive")
        {
            bail!("分卷压缩包不完整或缺失分卷: {stderr_str}");
        }
        bail!("解压执行失败: {stderr_str}");
    }

    // Clean macOS and Windows noise files from staging
    clean_staging_junk(&staging_dir);

    // Repair Shift-JIS / GBK mojibake filenames produced by non-UTF8 archive headers
    repair_staging_mojibake(&staging_dir);

    // Smart flatten: if staging_dir only contains 1 subfolder and no files, flatten it
    if let Err(error) = flatten_single_wrapper(&staging_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(error);
    }

    // Fast path: if final_target_dir does not exist yet (e.g. unpacking to a new folder),
    // atomically rename the staging directory directly to avoid iterating and moving thousands
    // of individual files and checking existence one-by-one.
    // Files, not top-level entries: an archive holding two folders with 500
    // files each reported `extracted_count: 2`, and the UI shows this number.
    let extracted_files = count_staged_files(&staging_dir);
    let published = (|| -> Result<()> {
        if !final_target_dir.exists() && std::fs::rename(&staging_dir, &final_target_dir).is_ok() {
            return Ok(());
        }
        std::fs::create_dir_all(&final_target_dir)
            .with_context(|| format!("create final target dir: {}", final_target_dir.display()))?;
        move_staging_to_target(&staging_dir, &final_target_dir)?;
        Ok(())
    })();
    if let Err(error) = published {
        // A failure here used to return with `.extracting_<uuid>` left in the
        // media folder: the dot prefix hides it from the scanner, so every
        // failed extraction silently kept its staging bytes forever.
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(error);
    }
    let _ = std::fs::remove_dir_all(&staging_dir);
    let extracted_count = extracted_files;

    Ok(PreparedExtractResult {
        response: ExtractResponse {
            ok: true,
            extracted_count,
            target_dir: final_target_dir.to_string_lossy().to_string(),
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
    let mut recycled = false;
    let recycle_target = crate::recycle::get_recycle_target_setting(conn);
    let prefer_system = recycle_target != "app";
    for vol_path in all_volumes {
        if !vol_path.exists() {
            continue;
        }
        let vol_str = vol_path.to_string_lossy().to_string();
        match crate::media_serve::delete_item_to_recycle(conn, &vol_str, roots) {
            Ok(_) => {
                recycled = true;
            }
            Err((axum::http::StatusCode::NOT_FOUND, _)) => {
                if crate::media_serve::move_into_recycle(vol_path, Some(roots), prefer_system)
                    .is_ok()
                {
                    recycled = true;
                }
            }
            Err(_) => {}
        }
    }
    recycled
}

/// Safely extract an archive into target directory, clean junk, smart-flatten, and optionally recycle source.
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
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn remove_symlink_or_junction(path: &Path) {
    // On Windows, directory symlinks and NTFS junctions require `remove_dir`
    // (never `remove_dir_all`) while file symlinks require `remove_file`.
    if std::fs::remove_file(path).is_err() {
        let _ = std::fs::remove_dir(path);
    }
}

fn clean_staging_junk(dir: &Path) {
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for entry in read.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if is_symlink_or_reparse_point(&meta) {
            remove_symlink_or_junction(&p);
            continue;
        }
        let is_real_dir = meta.is_dir();
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname == "__MACOSX"
            || fname == ".DS_Store"
            || fname == "Thumbs.db"
            || fname == "desktop.ini"
        {
            if is_real_dir {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
            continue;
        }
        if is_real_dir {
            clean_staging_junk(&p);
        }
    }
}

fn flatten_single_wrapper(staging_dir: &Path) -> Result<()> {
    let entries: Vec<_> = std::fs::read_dir(staging_dir)
        .with_context(|| format!("read staging dir for flatten: {}", staging_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("iterate staging dir for flatten: {}", staging_dir.display()))?;
    let non_hidden: Vec<_> = entries
        .into_iter()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();

    if non_hidden.len() == 1 {
        let entry = &non_hidden[0];
        let is_real_dir = entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink());
        if is_real_dir {
            let single_dir = entry.path();
            // Move wrapper aside first so a child with the same name (`Foo/Foo`)
            // can be promoted cleanly to `staging_dir/Foo` without colliding
            // with the wrapper directory itself.
            let temp_dir = staging_dir.join(format!(".flatten_{}", uuid::Uuid::new_v4().simple()));
            std::fs::rename(&single_dir, &temp_dir).with_context(|| {
                format!("stage wrapper dir '{}' for flatten", single_dir.display())
            })?;
            let children: Vec<_> = std::fs::read_dir(&temp_dir)
                .with_context(|| format!("read wrapper dir '{}'", temp_dir.display()))?
                .collect::<std::io::Result<Vec<_>>>()
                .with_context(|| format!("iterate wrapper dir '{}'", temp_dir.display()))?;
            for child in children {
                let dest = staging_dir.join(child.file_name());
                std::fs::rename(child.path(), &dest).with_context(|| {
                    format!(
                        "flatten entry '{}' into '{}'",
                        child.path().display(),
                        dest.display()
                    )
                })?;
            }
            std::fs::remove_dir(&temp_dir).with_context(|| {
                format!("remove empty flattened wrapper '{}'", temp_dir.display())
            })?;
        }
    }
    Ok(())
}

/// Regular files under `root`, recursively.
fn count_staged_files(root: &Path) -> usize {
    let mut count = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                Ok(kind) if kind.is_file() => count += 1,
                _ => {}
            }
        }
    }
    count
}

fn move_staging_to_target(staging_dir: &Path, target_dir: &Path) -> Result<usize> {
    let mut count = 0;
    let entries: Vec<_> = std::fs::read_dir(staging_dir)
        .context("read staging directory")?
        .flatten()
        .collect();

    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let src = entry.path();
        if file_type.is_symlink() {
            let _ = std::fs::remove_file(&src);
            continue;
        }
        let name = entry.file_name();
        let mut dest = target_dir.join(&name);

        // If target file/dir already exists, generate a safe unique name
        if dest.exists() {
            let (stem, ext) = if src.is_dir() {
                (name.to_string_lossy().to_string(), String::new())
            } else {
                let stem = src
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let ext = src
                    .extension()
                    .map(|s| format!(".{}", s.to_string_lossy()))
                    .unwrap_or_default();
                (stem, ext)
            };
            let mut idx = 1;
            while dest.exists() && idx < 1000 {
                let new_name = format!("{stem} ({idx}){ext}");
                dest = target_dir.join(new_name);
                idx += 1;
            }
            if dest.exists() {
                let unique = uuid::Uuid::new_v4().simple();
                dest = target_dir.join(format!("{stem}_{unique}{ext}"));
            }
        }

        // Try atomic rename; if crossing volumes, copy and delete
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
        let sp = entry.path();
        let dp = dest.join(entry.file_name());
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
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
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp < 0x80 {
            out.push(cp as u8);
        } else {
            let idx = CP437_HIGH_CHARS.iter().position(|&c| c == ch)?;
            out.push((0x80 + idx) as u8);
        }
    }
    Some(out)
}

fn encode_latin1_exact(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp <= 0xFF {
            out.push(cp as u8);
        } else {
            return None;
        }
    }
    Some(out)
}

fn encode_encoding_exact(s: &str, enc: &'static encoding_rs::Encoding) -> Option<Vec<u8>> {
    let (cow, _, had_unmappable) = enc.encode(s);
    if had_unmappable {
        None
    } else {
        Some(cow.into_owned())
    }
}

fn decode_encoding_exact(bytes: &[u8], enc: &'static encoding_rs::Encoding) -> Option<String> {
    enc.decode_without_bom_handling_and_without_replacement(bytes)
        .map(|cow| cow.into_owned())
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
        if cp < 0x80 {
            score += 0.5;
            continue;
        }
        if (0x3040..=0x309F).contains(&cp)
            || (0x30A0..=0x30FF).contains(&cp)
            || (0x3000..=0x303F).contains(&cp)
            || (0xFF01..=0xFF5E).contains(&cp)
        {
            score += 3.0;
            continue;
        }
        if (0xFF61..=0xFF9F).contains(&cp) {
            score -= 2.0;
            continue;
        }
        if (0x0080..=0x024F).contains(&cp) || (0x2500..=0x257F).contains(&cp) {
            score -= 4.0;
            continue;
        }
        if (0x4E00..=0x9FFF).contains(&cp) {
            let mut buf = [0u8; 4];
            let sub = ch.encode_utf8(&mut buf);
            let (gbk_bytes, _, had_err) = encoding_rs::GBK.encode(sub);
            if !had_err
                && gbk_bytes.len() == 2
                && (0xB0..=0xF7).contains(&gbk_bytes[0])
                && (0xA1..=0xFE).contains(&gbk_bytes[1])
            {
                score += 2.0;
            } else {
                score -= 2.5;
            }
        } else {
            score += 0.5;
        }
    }
    score
}

/// Detect reversible Shift-JIS / GBK / UTF-8 mojibake on a single path segment.
/// Returns `Some(recovered_name)` only when a lossless byte round-trip yields a
/// significantly cleaner filename.
pub fn try_recover_mojibake(name: &str) -> Option<String> {
    if name.is_empty() || name.is_ascii() || name.contains('\u{FFFD}') {
        return None;
    }
    let orig_score = char_quality_score(name);
    let mut best_name: Option<String> = None;
    let mut best_score = orig_score;

    let raw_candidates: [Option<Vec<u8>>; 5] = [
        encode_encoding_exact(name, encoding_rs::GBK),
        encode_encoding_exact(name, encoding_rs::GB18030),
        encode_encoding_exact(name, encoding_rs::SHIFT_JIS),
        encode_cp437_exact(name),
        encode_latin1_exact(name),
    ];
    let target_encodings: [&'static encoding_rs::Encoding; 3] = [
        encoding_rs::UTF_8,
        encoding_rs::SHIFT_JIS,
        encoding_rs::GB18030,
    ];

    for raw in raw_candidates.into_iter().flatten() {
        for dst_enc in target_encodings {
            let Some(cand) = decode_encoding_exact(&raw, dst_enc) else {
                continue;
            };
            if cand == name
                || cand.is_empty()
                || cand == "."
                || cand == ".."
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
    // Bottom-up so children are renamed before their parent directory.
    paths.sort_by_key(|p| std::cmp::Reverse(p.components().count()));

    let mut fixed = 0usize;
    for p in paths {
        if !p.exists() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(recovered) = try_recover_mojibake(name) else {
            continue;
        };
        let Some(parent) = p.parent() else {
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
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("psd")
                || ext.eq_ignore_ascii_case("psb")
                || ext.eq_ignore_ascii_case("clip")
        })
}

/// Compress a raw `.psd` / `.psb` / `.clip` source file into an unencrypted `.7z`
/// cold-storage archive in the same folder, verify with `7zz t`, and recycle the
/// original raw source file.
pub struct ColdStoragePackedArchive {
    pub source_name: String,
    pub archive_name: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub saved_bytes: i64,
}

/// Compress and verify a raw source file into `.7z` without holding any SQLite connection.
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
    let source_name = source_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = source_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "source".to_string());
    let original_size = std::fs::metadata(source_path)
        .with_context(|| format!("stat source file: {}", source_path.display()))?
        .len();

    let mut final_7z = parent_dir.join(format!("{stem}.7z"));
    if final_7z.exists() {
        let mut idx = 1usize;
        loop {
            let suffix = if idx == 1 {
                format!("{stem}_source.7z")
            } else {
                format!("{stem}_source_{idx}.7z")
            };
            let cand = parent_dir.join(suffix);
            if !cand.exists() {
                final_7z = cand;
                break;
            }
            idx += 1;
        }
    }

    let temp_7z = parent_dir.join(format!(".compressing_{}.7z", uuid::Uuid::new_v4().simple()));
    let _ = std::fs::remove_file(&temp_7z);

    let compress_out = {
        let _slot = SevenZSlotGuard::acquire_blocking()?;
        let mut cmd = Command::new(bin);
        cmd.arg("a")
            .arg("-t7z")
            .arg("-mx=5")
            .arg("-m0=lzma2")
            .arg("-y")
            .arg("-bsp0")
            .arg("-bd")
            .arg("--")
            .arg(&temp_7z)
            .arg(source_path);
        match run_command_output_with_timeout(
            &mut cmd,
            compress_timeout,
            SEVENZ_VERIFY_MAX_STDOUT_BYTES,
            SEVENZ_MAX_STDERR_BYTES,
            "7z compress command",
        ) {
            Ok(out) => out,
            Err(err) => {
                let _ = std::fs::remove_file(&temp_7z);
                return Err(err);
            }
        }
    };

    if !compress_out.status.success() {
        let _ = std::fs::remove_file(&temp_7z);
        let stderr = String::from_utf8_lossy(&compress_out.stderr);
        bail!("7z 压缩失败: {stderr}");
    }

    let verify_out = {
        let _slot = SevenZSlotGuard::acquire_blocking()?;
        let mut cmd = Command::new(bin);
        cmd.arg("t")
            .arg("-y")
            .arg("-bsp0")
            .arg("-bd")
            .arg("--")
            .arg(&temp_7z);
        match run_command_output_with_timeout(
            &mut cmd,
            verify_timeout,
            SEVENZ_VERIFY_MAX_STDOUT_BYTES,
            SEVENZ_MAX_STDERR_BYTES,
            "7z verify command",
        ) {
            Ok(out) => out,
            Err(err) => {
                let _ = std::fs::remove_file(&temp_7z);
                return Err(err);
            }
        }
    };

    let compressed_size = std::fs::metadata(&temp_7z).map(|m| m.len()).unwrap_or(0);
    if !verify_out.status.success() || compressed_size == 0 {
        let _ = std::fs::remove_file(&temp_7z);
        let stderr = String::from_utf8_lossy(&verify_out.stderr);
        bail!("7z 完整性校验未通过: {stderr}");
    }

    if let Err(err) = std::fs::rename(&temp_7z, &final_7z) {
        let _ = std::fs::remove_file(&temp_7z);
        return Err(err).context("publish compressed .7z archive");
    }

    let archive_name = final_7z
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let saved_bytes = (original_size as i64).saturating_sub(compressed_size as i64);

    Ok(ColdStoragePackedArchive {
        source_name,
        archive_name,
        original_size,
        compressed_size,
        saved_bytes,
    })
}

pub fn recycle_compressed_source_file(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    source_path: &Path,
) -> bool {
    let source_str = source_path.to_string_lossy().to_string();
    let recycle_target = crate::recycle::get_recycle_target_setting(conn);
    let prefer_system = recycle_target != "app";
    match crate::media_serve::delete_item_to_recycle(conn, &source_str, roots) {
        Ok(_) => true,
        Err((axum::http::StatusCode::NOT_FOUND, _)) => {
            crate::media_serve::move_into_recycle(source_path, Some(roots), prefer_system).is_ok()
        }
        Err(_) => false,
    }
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

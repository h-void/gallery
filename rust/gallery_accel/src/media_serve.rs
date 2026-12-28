//! Native media serve (file/stream/text/delete + video frame via ffmpeg) and shared media plumbing.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::hash::Hash;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::fs_util::safe_canonicalize;
#[cfg(not(target_os = "linux"))]
use crate::media_roots::path_under_authorized_roots;
use crate::media_roots::{is_persistent_data_path, MediaRoots};
use crate::media_type::media_type_for_file;
pub(crate) use crate::model_config::non_empty_env as env_non_empty;
use crate::model_config::{
    env_parse as raw_env_parse, lock_unpoison, query_all, query_opt_val, sql_placeholders,
};

const TEXT_PREVIEW_MAX_BYTES: u64 = 512 * 1024;
const TRANSCODE_MARKER_STALE_AFTER: Duration = Duration::from_secs(60 * 60);
const VIDEO_FRAME_EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);
const VIDEO_FRAME_CACHE_VERSION: u32 = 1;
const DEFAULT_VIDEO_FRAME_CACHE_MAX_BYTES: u64 = 2_000_000_000;
const DEFAULT_VIDEO_TRANSCODE_CACHE_MAX_BYTES: u64 = 900_000_000;
const VIDEO_FRAME_CACHE_CLEANUP_INTERVAL: u64 = 300;
static VIDEO_FRAME_CACHE_LAST_CLEANUP: AtomicU64 = AtomicU64::new(0);
static ATOMIC_PART_SEQ: AtomicU64 = AtomicU64::new(0);

const FFMPEG_SLOT_WAIT: Duration = Duration::from_secs(60);
const TRANSCODE_TOTAL_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

// ---------------------------------------------------------------------------
// Shared env, time, concurrency, cache & bounded subprocess primitives
// ---------------------------------------------------------------------------

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn now_unix_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    raw_env_parse(key).unwrap_or(default)
}

pub(crate) fn env_parse_pos<T: std::str::FromStr + PartialOrd + Default>(
    key: &str,
    default: T,
) -> T {
    raw_env_parse::<T>(key)
        .filter(|v| *v > T::default())
        .unwrap_or(default)
}

pub(crate) fn resolve_cache_dir(
    primary_env: &str,
    preview_subdir: Option<&str>,
    fallback: Option<PathBuf>,
) -> Option<PathBuf> {
    env_non_empty(primary_env)
        .map(PathBuf::from)
        .or_else(|| {
            let sub = preview_subdir?;
            env_non_empty("IMAGE_PREVIEW_CACHE_DIR").map(|p| PathBuf::from(p).join(sub))
        })
        .or(fallback)
}

pub(crate) fn path_file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn file_mtime_nanos_size(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

pub(crate) fn has_ext_ci(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub(crate) fn is_single_volume_with_ext(path: &Path, exts: &[&str]) -> bool {
    path.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
        !crate::media_type::is_primary_part_archive(n)
            && !crate::media_type::is_secondary_archive_volume(n)
            && has_ext_ci(path, exts)
    })
}

/// Normalize and reject unsafe/junk ZIP entry paths shared by ugoira and OPDS reader.
pub(crate) fn sanitize_zip_entry_path(raw: &str, reject_special: bool) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains('\0')
        || (reject_special
            && (trimmed.starts_with('@') || trimmed.chars().any(|c| matches!(c, ':' | '*' | '?'))))
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg == ".." || seg.eq_ignore_ascii_case("__MACOSX") {
            return None;
        }
        if !seg.is_empty() && seg != "." {
            parts.push(seg);
        }
    }
    let fb = parts.first()?.as_bytes();
    if fb.len() >= 2 && fb[0].is_ascii_alphabetic() && fb[1] == b':' {
        return None;
    }
    let base = *parts.last()?;
    if base.starts_with("._")
        || base.eq_ignore_ascii_case(".DS_Store")
        || base.eq_ignore_ascii_case("Thumbs.db")
    {
        return None;
    }
    Some(parts.join("/"))
}

/// Bounded in-memory cache with optional TTL, shared across root, archive, ugoira & 7z caches.
pub(crate) struct BoundedTtlCache<K, V> {
    inner: OnceLock<StdMutex<HashMap<K, (V, Instant)>>>,
    max_entries: usize,
    ttl: Option<Duration>,
}

impl<K: Eq + Hash, V: Clone> BoundedTtlCache<K, V> {
    pub(crate) const fn new(max_entries: usize, ttl: Option<Duration>) -> Self {
        Self {
            inner: OnceLock::new(),
            max_entries,
            ttl,
        }
    }

    fn map(&self) -> &StdMutex<HashMap<K, (V, Instant)>> {
        self.inner.get_or_init(|| StdMutex::new(HashMap::new()))
    }

    pub(crate) fn get<Q: ?Sized + Eq + Hash>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
    {
        let g = self.map().lock().ok()?;
        let (val, at) = g.get(key)?;
        self.ttl
            .is_none_or(|t| at.elapsed() < t)
            .then(|| val.clone())
    }

    pub(crate) fn insert(&self, key: K, val: V) {
        if let Ok(mut g) = self.map().lock() {
            if g.len() >= self.max_entries {
                g.clear();
            }
            g.insert(key, (val, Instant::now()));
        }
    }
}

pub(crate) fn blake3_file_key(
    canonical: &Path,
    prefix: &[u8],
    suffix: &[u8],
) -> Option<(String, u64)> {
    let (modified, size) = file_mtime_nanos_size(canonical)?;
    let mut h = blake3::Hasher::new();
    h.update(prefix);
    h.update(canonical.to_string_lossy().as_bytes());
    h.update(&size.to_le_bytes());
    h.update(&modified.to_le_bytes());
    h.update(suffix);
    Some((h.finalize().to_hex().to_string(), size))
}

pub(crate) fn touch_atime_file(dir: &Path) {
    let _ = std::fs::write(dir.join(".atime"), now_unix_secs().to_string());
}

pub(crate) fn next_temp_seq() -> u64 {
    ATOMIC_PART_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Bounded blocking concurrency gate shared across ffmpeg, 7z and preview decode slots.
pub(crate) struct SlotGate {
    active: StdMutex<usize>,
    cv: Condvar,
}

impl SlotGate {
    pub(crate) const fn new() -> Self {
        Self {
            active: StdMutex::new(0),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn acquire(&'static self, limit: usize, wait: Duration) -> Option<SlotGuard> {
        let mut active = lock_unpoison(&self.active);
        let deadline = Instant::now() + wait;
        while *active >= limit {
            let rem = deadline.checked_duration_since(Instant::now())?;
            active = self
                .cv
                .wait_timeout(active, rem)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *active += 1;
        Some(SlotGuard(self))
    }
}

pub(crate) struct SlotGuard(&'static SlotGate);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut active = lock_unpoison(&self.0.active);
        *active = active.saturating_sub(1);
        self.0.cv.notify_one();
    }
}

pub(crate) type FlightSignal = Arc<(StdMutex<bool>, Condvar)>;

pub(crate) struct FlightGuard<K: Eq + Hash + Clone + 'static> {
    map: &'static StdMutex<HashMap<K, FlightSignal>>,
    key: K,
    signal: FlightSignal,
}

impl<K: Eq + Hash + Clone + 'static> Drop for FlightGuard<K> {
    fn drop(&mut self) {
        lock_unpoison(self.map).remove(&self.key);
        let (done, cv) = &*self.signal;
        *lock_unpoison(done) = true;
        cv.notify_all();
    }
}

pub(crate) enum FlightTicket<K: Eq + Hash + Clone + 'static> {
    Leader(FlightGuard<K>),
    Follower(FlightSignal),
}

pub(crate) struct InFlightMap<K: Eq + Hash + Clone + 'static>(
    OnceLock<StdMutex<HashMap<K, FlightSignal>>>,
);

impl<K: Eq + Hash + Clone + 'static> InFlightMap<K> {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    pub(crate) fn claim(&'static self, key: K) -> FlightTicket<K> {
        let mutex = self.0.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut map = lock_unpoison(mutex);
        if let Some(existing) = map.get(&key) {
            return FlightTicket::Follower(Arc::clone(existing));
        }
        let signal = Arc::new((StdMutex::new(false), Condvar::new()));
        map.insert(key.clone(), Arc::clone(&signal));
        FlightTicket::Leader(FlightGuard {
            map: mutex,
            key,
            signal,
        })
    }
}

pub(crate) fn wait_flight_signal(signal: &FlightSignal, timeout: Duration) -> bool {
    let (done, cv) = &**signal;
    let mut finished = lock_unpoison(done);
    let deadline = Instant::now() + timeout;
    while !*finished {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        finished = cv
            .wait_timeout(finished, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    true
}

pub(crate) struct AtomicFlagGuard(pub &'static AtomicBool);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn spawn_cache_gc(
    name: &str,
    guard: AtomicFlagGuard,
    f: impl FnOnce() + Send + 'static,
) {
    {
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _guard = guard;
                f();
            });
    }
}

pub(crate) fn try_enter_cache_gc(
    in_flight: &'static AtomicBool,
    periodic: Option<(&'static AtomicU64, u64)>,
) -> Option<AtomicFlagGuard> {
    let now = now_unix_secs();
    if let Some((last_atom, interval)) = periodic {
        let last = last_atom.load(Ordering::Relaxed);
        if last > 0 && now.saturating_sub(last) < interval {
            return None;
        }
    }
    in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()?;
    let guard = AtomicFlagGuard(in_flight);
    if let Some((last_atom, interval)) = periodic {
        let last = last_atom.load(Ordering::Relaxed);
        if last > 0 && now.saturating_sub(last) < interval {
            return None;
        }
        last_atom
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
    }
    Some(guard)
}

/// RAII cleanup guard for temporary staging files or directories.
pub(crate) struct TempPathGuard {
    path: PathBuf,
    is_dir: bool,
    active: bool,
}

impl TempPathGuard {
    fn new(path: PathBuf, is_dir: bool) -> Self {
        Self {
            path,
            is_dir,
            active: true,
        }
    }
    pub(crate) fn file(path: PathBuf) -> Self {
        Self::new(path, false)
    }
    pub(crate) fn dir(path: PathBuf) -> Self {
        Self::new(path, true)
    }
    pub(crate) fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.is_dir {
            let _ = std::fs::remove_dir_all(&self.path);
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(crate) fn write_file_atomic(target: &Path, bytes: &[u8], windows_replace_retry: bool) -> bool {
    let (Some(parent), Some(fname)) = (
        target.parent(),
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty()),
    ) else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp = parent.join(format!(
        "{fname}.part-{}-{}",
        std::process::id(),
        next_temp_seq()
    ));
    let published = std::fs::write(&tmp, bytes).is_ok() && {
        if std::fs::rename(&tmp, target).is_ok() {
            true
        } else if cfg!(windows) && windows_replace_retry {
            let _ = std::fs::remove_file(target);
            std::fs::rename(&tmp, target).is_ok()
        } else {
            false
        }
    };
    if !published {
        let _ = std::fs::remove_file(&tmp);
    }
    published
}

pub(crate) fn lru_target_bytes(max_bytes: u64, reserve_bytes: u64) -> u64 {
    max_bytes
        .saturating_mul(9)
        .checked_div(10)
        .unwrap_or(0)
        .saturating_sub(reserve_bytes)
}

fn evict_lru_entries<F: FnMut(&Path) -> std::io::Result<()>>(
    mut entries: Vec<(SystemTime, u64, PathBuf)>,
    total: &mut u64,
    target: u64,
    mut remove: F,
) -> usize {
    if *total <= target {
        return 0;
    }
    entries.sort_by_key(|(ts, _, _)| *ts);
    let mut removed = 0usize;
    for (_, size, path) in entries {
        if *total <= target {
            break;
        }
        if remove(&path).is_ok() {
            *total = total.saturating_sub(size);
            removed += 1;
        }
    }
    removed
}

/// Sweep stale `.part` leftovers and evict oldest files matching `ext` to stay
/// within 90% of `max_bytes` minus `reserve_bytes`. Returns `(removed, remaining_bytes)`.
pub(crate) fn cleanup_lru_files(
    root: &Path,
    max_depth: usize,
    ext: &str,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<(usize, u64)> {
    cleanup_lru_files_exts(root, max_depth, &[ext], max_bytes, reserve_bytes)
}

pub(crate) fn cleanup_lru_files_exts(
    root: &Path,
    max_depth: usize,
    exts: &[&str],
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<(usize, u64)> {
    let trim_entries = max_bytes > 0;
    let (mut total, mut entries, now) = (0u64, Vec::new(), SystemTime::now());
    for entry in walkdir::WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
    {
        let name = entry.file_name().to_string_lossy();
        if name.ends_with(".part") || name.contains(".part-") {
            if entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= Duration::from_secs(300))
            {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        if !entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.contains(&e))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let size = meta.len();
        total = total.saturating_add(size);
        if trim_entries {
            entries.push((
                meta.modified().unwrap_or(UNIX_EPOCH),
                size,
                entry.into_path(),
            ));
        }
    }
    if !trim_entries {
        return Ok((0, total));
    }
    let removed = evict_lru_entries(
        entries,
        &mut total,
        lru_target_bytes(max_bytes, reserve_bytes),
        |p| std::fs::remove_file(p),
    );
    Ok((removed, total))
}

/// Evict least-recently-used subdirectories under `root` (by `.atime` / file mtime).
pub(crate) fn cleanup_lru_dirs<F: FnMut(&Path) -> bool>(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
    mut should_skip: F,
) -> std::io::Result<usize> {
    if max_bytes == 0 || !root.is_dir() {
        return Ok(0);
    }
    let (mut total, mut dirs) = (0u64, Vec::new());
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if !path.is_dir() || should_skip(&path) {
            continue;
        }
        let mut dir_size = 0u64;
        let mut last_used = path
            .join(".atime")
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        for meta in walkdir::WalkDir::new(&path)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|c| c.file_type().is_file())
            .filter_map(|c| c.metadata().ok())
        {
            dir_size = dir_size.saturating_add(meta.len());
            if let Ok(mtime) = meta.modified() {
                last_used = last_used.max(mtime);
            }
        }
        total = total.saturating_add(dir_size);
        dirs.push((last_used, dir_size, path));
    }
    Ok(evict_lru_entries(
        dirs,
        &mut total,
        lru_target_bytes(max_bytes, reserve_bytes),
        |p| std::fs::remove_dir_all(p),
    ))
}

pub(crate) fn read_bounded_and_drain<R: Read>(
    mut reader: R,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.by_ref().take(max_bytes).read_to_end(&mut buf)?;
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    Ok(buf)
}

pub(crate) fn wait_child_until(
    child: &mut Child,
    deadline: Instant,
    fixed_poll: Option<Duration>,
) -> std::io::Result<Option<ExitStatus>> {
    let mut polls = 0u32;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let step =
            fixed_poll.unwrap_or_else(|| Duration::from_millis(if polls < 20 { 5 } else { 25 }));
        polls = polls.saturating_add(1);
        std::thread::sleep(step.min(deadline - now));
    }
}

#[derive(Debug)]
pub(crate) enum BoundedCmdError {
    Spawn(std::io::Error),
    MissingPipe,
    TimedOut,
    OutputTooLarge,
    Io(std::io::Error),
}

impl BoundedCmdError {
    pub(crate) fn into_anyhow(self, label: &str, timeout: Option<Duration>) -> anyhow::Error {
        match self {
            Self::Spawn(e) => anyhow::Error::new(e).context(format!("spawn {label}")),
            Self::MissingPipe => anyhow!("missing child stdio pipe for {label}"),
            Self::TimedOut => match timeout {
                Some(t) => anyhow!("{label} timed out after {}s", t.as_secs()),
                None => anyhow!("{label} timed out"),
            },
            Self::OutputTooLarge => anyhow!("{label} output exceeded size limit"),
            Self::Io(e) => anyhow::Error::new(e).context(format!("wait for {label}")),
        }
    }
}

/// Spawn `cmd` with null stdin, piped stdout, and optional piped stderr (`max_stderr > 0`),
/// enforce `timeout` and output bounds, and always kill+reap+join on every exit path.
pub(crate) fn run_cmd_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: u64,
    max_stderr: u64,
    strict_stdout_limit: bool,
) -> std::result::Result<Output, BoundedCmdError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if max_stderr > 0 {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = cmd.spawn().map_err(BoundedCmdError::Spawn)?;
    let Some(stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(BoundedCmdError::MissingPipe);
    };
    let stderr_drain = if max_stderr > 0 {
        let Some(stderr_pipe) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(BoundedCmdError::MissingPipe);
        };
        Some(std::thread::spawn(move || {
            read_bounded_and_drain(stderr_pipe, max_stderr)
        }))
    } else {
        None
    };

    fn cleanup<T>(
        child: &mut Child,
        stdout_t: Option<std::thread::JoinHandle<T>>,
        stderr_t: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>,
    ) {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(t) = stdout_t {
            let _ = t.join();
        }
        if let Some(t) = stderr_t {
            let _ = t.join();
        }
    }

    fn join_pipe(h: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>) -> Vec<u8> {
        h.and_then(|t| t.join().ok())
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    let deadline = Instant::now() + timeout;
    if strict_stdout_limit {
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let res = stdout_pipe.take(max_stdout + 1).read_to_end(&mut buf);
            let _ = tx.send((buf, res));
        });
        let stdout = match rx.recv_timeout(timeout) {
            Ok((buf, Ok(_))) if buf.len() as u64 <= max_stdout => buf,
            other => {
                cleanup(&mut child, Some(stdout_t), stderr_drain);
                return Err(match other {
                    Ok((_, Ok(_))) => BoundedCmdError::OutputTooLarge,
                    Ok((_, Err(err))) => BoundedCmdError::Io(err),
                    Err(_) => BoundedCmdError::TimedOut,
                });
            }
        };
        let status = match wait_child_until(&mut child, deadline, None) {
            Ok(Some(s)) => s,
            other => {
                cleanup(&mut child, Some(stdout_t), stderr_drain);
                return Err(match other {
                    Err(err) => BoundedCmdError::Io(err),
                    _ => BoundedCmdError::TimedOut,
                });
            }
        };
        let _ = stdout_t.join();
        return Ok(Output {
            status,
            stdout,
            stderr: join_pipe(stderr_drain),
        });
    }
    let stdout_t = std::thread::spawn(move || read_bounded_and_drain(stdout_pipe, max_stdout));
    match wait_child_until(&mut child, deadline, None) {
        Ok(Some(status)) => Ok(Output {
            status,
            stdout: join_pipe(Some(stdout_t)),
            stderr: join_pipe(stderr_drain),
        }),
        other => {
            cleanup(&mut child, Some(stdout_t), stderr_drain);
            Err(match other {
                Err(err) => BoundedCmdError::Io(err),
                _ => BoundedCmdError::TimedOut,
            })
        }
    }
}

pub(crate) enum ZipReadErr {
    IsDir,
    TooLarge,
    Io,
}

pub(crate) fn read_bounded_zip_file<R: Read>(
    entry: &mut zip::read::ZipFile<'_, R>,
    max_bytes: u64,
) -> std::result::Result<Vec<u8>, ZipReadErr> {
    if entry.is_dir() {
        return Err(ZipReadErr::IsDir);
    }
    if entry.size() > max_bytes {
        return Err(ZipReadErr::TooLarge);
    }
    let mut buf = Vec::with_capacity((entry.size() as usize).min(4 * 1024 * 1024));
    entry
        .by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|_| ZipReadErr::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(ZipReadErr::TooLarge);
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// FFmpeg slot gate, path resolution, HTTP file serving, SFW enforcement
// ---------------------------------------------------------------------------

static FFMPEG_GATE: SlotGate = SlotGate::new();

fn ffmpeg_max_concurrency() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_parse_pos("FFMPEG_MAX_CONCURRENCY", 2))
}

/// Bounds concurrent ffmpeg child processes across every spawn site.
pub(crate) struct FfmpegSlotGuard(#[allow(dead_code)] SlotGuard);

impl FfmpegSlotGuard {
    pub(crate) fn acquire_blocking() -> Result<Self> {
        FFMPEG_GATE
            .acquire(ffmpeg_max_concurrency(), FFMPEG_SLOT_WAIT)
            .map(Self)
            .ok_or_else(|| {
                anyhow!(
                    "ffmpeg concurrency slot busy for over {FFMPEG_SLOT_WAIT:?}; request rejected"
                )
            })
    }
}

pub(crate) fn err_json(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Value) {
    (status, json!({"error": msg.into()}))
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

fn path_key(path: &str) -> String {
    let normalized = normalize_slashes(path);
    let plain = normalized.strip_prefix("//?/").unwrap_or(&normalized);
    #[cfg(windows)]
    {
        plain.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        plain.to_string()
    }
}

fn capture_character_ref_snapshot(
    conn: &rusqlite::Connection,
    item_id: i64,
) -> Result<(String, String)> {
    let rows = query_all(
        conn,
        "SELECT id, character_id, embedding, embedding_dim, embedding_model_repo_id,
                embedding_model_variant, embedding_model_file, embedding_updated_at,
                source_type, created_at
         FROM character_references WHERE item_id=? ORDER BY id",
        [item_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                json!({
                    "character_id": row.get::<_, i64>(1)?,
                    "embedding": row.get::<_, Vec<u8>>(2)?,
                    "embedding_dim": row.get::<_, i64>(3)?,
                    "embedding_model_repo_id": row.get::<_, String>(4)?,
                    "embedding_model_variant": row.get::<_, String>(5)?,
                    "embedding_model_file": row.get::<_, String>(6)?,
                    "embedding_updated_at": row.get::<_, Option<f64>>(7)?,
                    "source_type": row.get::<_, String>(8)?,
                    "created_at": row.get::<_, f64>(9)?,
                }),
            ))
        },
    )?;
    let (mut tag_refs, mut non_tag_ids) = (Vec::new(), Vec::new());
    for (id, value) in rows {
        if value["source_type"] == "tag_single" {
            tag_refs.push(value);
        } else {
            non_tag_ids.push(id);
        }
    }
    Ok((
        serde_json::to_string(&tag_refs)?,
        serde_json::to_string(&non_tag_ids)?,
    ))
}

fn cached_canonical_root(root: &str) -> Option<PathBuf> {
    static CACHE: BoundedTtlCache<String, PathBuf> =
        BoundedTtlCache::new(128, Some(Duration::from_secs(15)));
    if let Some(canon) = CACHE.get(root) {
        return Some(canon);
    }
    let canon = safe_canonicalize(Path::new(root)).ok()?;
    CACHE.insert(root.to_string(), canon.clone());
    Some(canon)
}

fn is_canonical_under_allowed_root(canon: &Path, allowed: &[String]) -> bool {
    let logical = normalize_slashes(&canon.to_string_lossy());
    let logical_plain = logical.strip_prefix("//?/").unwrap_or(&logical);
    allowed.iter().any(|root| {
        if let Some(root_canon) = cached_canonical_root(root) {
            let root_s = normalize_slashes(&root_canon.to_string_lossy());
            logical == root_s
                || logical.starts_with(&format!("{root_s}/"))
                || logical.starts_with(&format!("{root_s}\\"))
        } else {
            let root_s = root.trim_end_matches(['/', '\\']);
            logical_plain == root_s || logical_plain.starts_with(&format!("{root_s}/"))
        }
    })
}

/// Resolve a media path only if it lies under configured authorized media roots.
pub fn resolve_allowed_path(path: &str, roots: &MediaRoots) -> Result<PathBuf> {
    let cleaned = normalize_slashes(path.trim());
    if cleaned.is_empty() || cleaned.split('/').any(|part| part == "..") {
        return Err(anyhow!("path not allowed"));
    }
    let allowed = roots.allowed_roots();
    let mut candidates = Vec::with_capacity(2);
    if let Ok(mapped) = roots.map_to_real(&cleaned) {
        candidates.push(mapped);
    }
    let fallback = PathBuf::from(&cleaned);
    if candidates.first() != Some(&fallback) {
        candidates.push(fallback);
    }
    for cand in candidates {
        let Ok(canonical) = safe_canonicalize(&cand) else {
            continue;
        };
        if !is_persistent_data_path(&canonical)
            && is_canonical_under_allowed_root(&canonical, &allowed)
            && canonical.is_file()
        {
            return Ok(canonical);
        }
    }
    Err(anyhow!("file not found or not allowed"))
}

/// Whitelist renderable image/video/audio types; force all other types to attachment download.
pub fn inline_media_headers(full: &Path) -> (String, Option<String>) {
    const INLINE_AUDIO: &[&str] = &["mp3", "m4a", "aac", "ogg", "oga", "opus", "wav", "flac"];
    let name = path_file_name_string(full);
    let ext = name.rsplit('.').next().unwrap_or("");
    if matches!(media_type_for_file(&name), Some("image" | "video"))
        || INLINE_AUDIO.iter().any(|a| a.eq_ignore_ascii_case(ext))
    {
        let mime = mime_guess::from_path(full)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        (mime, None)
    } else {
        ("application/octet-stream".to_string(), Some(name))
    }
}

pub fn attachment_disposition(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '(' | ')' | ' ') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("attachment; filename=\"{fallback}\"")
}

struct OpenedMedia {
    file: File,
    len: u64,
    modified: Option<SystemTime>,
}

impl OpenedMedia {
    async fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path).await?;
        let meta = file.metadata().await?;
        Ok(Self {
            file,
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn media_etag(len: u64, modified: Option<SystemTime>) -> String {
    let stamp = modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("\"{len:x}-{stamp:x}\"")
}

fn http_date(time: SystemTime) -> String {
    let moment: chrono::DateTime<chrono::Utc> = time.into();
    moment.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn parse_http_date(value: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc2822(value.trim())
        .ok()
        .map(|p| p.with_timezone(&chrono::Utc).into())
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn not_modified_since(headers: &HeaderMap, etag: &str, modified: Option<SystemTime>) -> bool {
    if let Some(value) = header_str(headers, header::IF_NONE_MATCH) {
        let value = value.trim();
        return value == "*"
            || value
                .split(',')
                .any(|c| c.trim().strip_prefix("W/").unwrap_or(c.trim()) == etag);
    }
    let (Some(value), Some(modified)) = (header_str(headers, header::IF_MODIFIED_SINCE), modified)
    else {
        return false;
    };
    parse_http_date(value).is_some_and(|since| {
        !modified
            .duration_since(since)
            .is_ok_and(|elapsed| elapsed >= Duration::from_secs(1))
    })
}

fn if_range_allows(value: &str, etag: &str, modified: Option<SystemTime>) -> bool {
    let value = value.trim();
    if value.starts_with('"') || value.starts_with("W/") {
        return !value.starts_with("W/") && value == etag;
    }
    matches!(
        (parse_http_date(value), modified),
        (Some(since), Some(m)) if m.duration_since(since).is_ok_and(|e| e < Duration::from_secs(1))
    )
}

fn stream_chunk_capacity(total_bytes: u64) -> usize {
    total_bytes.clamp(4 * 1024, 128 * 1024) as usize
}

async fn file_response(
    opened: OpenedMedia,
    mime: &str,
    disposition: Option<&str>,
    headers: &HeaderMap,
    allow_ranges: bool,
) -> Result<Response, (StatusCode, Value)> {
    let OpenedMedia {
        mut file,
        len,
        modified,
    } = opened;
    let etag = media_etag(len, modified);
    let last_modified = modified.map(http_date);

    if not_modified_since(headers, &etag, modified) {
        let mut b = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag);
        if let Some(v) = &last_modified {
            b = b.header(header::LAST_MODIFIED, v);
        }
        return b.body(Body::empty()).map_err(internal);
    }

    let range = allow_ranges
        .then(|| header_str(headers, header::RANGE))
        .flatten()
        .filter(|_| {
            header_str(headers, header::IF_RANGE)
                .is_none_or(|ir| if_range_allows(ir, &etag, modified))
        });

    let base_headers = |status: StatusCode, content_len: u64| {
        let mut b = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag)
            .header(header::CONTENT_LENGTH, content_len);
        if let Some(v) = &last_modified {
            b = b.header(header::LAST_MODIFIED, v);
        }
        if let Some(name) = disposition {
            b = b.header(header::CONTENT_DISPOSITION, attachment_disposition(name));
        }
        b
    };

    if let Some(value) = range {
        match parse_bytes_range(value, len) {
            ParsedRange::Satisfiable(start, end) => {
                file.seek(SeekFrom::Start(start)).await.map_err(internal)?;
                let take = end - start + 1;
                return base_headers(StatusCode::PARTIAL_CONTENT, take)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                    .body(Body::from_stream(ReaderStream::with_capacity(
                        file.take(take),
                        stream_chunk_capacity(take),
                    )))
                    .map_err(internal);
            }
            ParsedRange::Unsatisfiable => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                    .body(Body::from(
                        json!({"error": "requested range not satisfiable"}).to_string(),
                    ))
                    .map_err(internal);
            }
            ParsedRange::Ignored => {}
        }
    }

    base_headers(StatusCode::OK, len)
        .body(Body::from_stream(ReaderStream::with_capacity(
            file,
            stream_chunk_capacity(len),
        )))
        .map_err(internal)
}

async fn open_and_serve_file(
    full: &Path,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let opened = OpenedMedia::open(full)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    let (mime, disposition) = inline_media_headers(full);
    file_response(opened, &mime, disposition.as_deref(), headers, true).await
}

pub async fn serve_file_response(
    path: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let full = resolve_allowed_path(path, roots)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    open_and_serve_file(&full, headers).await
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedRange {
    Satisfiable(u64, u64),
    Unsatisfiable,
    Ignored,
}

fn parse_bytes_range(header: &str, len: u64) -> ParsedRange {
    let Some((first, last)) = header
        .trim()
        .strip_prefix("bytes=")
        .filter(|r| !r.contains(','))
        .and_then(|r| r.split_once('-'))
    else {
        return ParsedRange::Ignored;
    };
    if !first
        .bytes()
        .chain(last.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return ParsedRange::Ignored;
    }
    if first.is_empty() {
        return match last.parse::<u64>() {
            Ok(0) => ParsedRange::Unsatisfiable,
            Ok(_) if len == 0 => ParsedRange::Unsatisfiable,
            Ok(suffix) => ParsedRange::Satisfiable(len.saturating_sub(suffix), len - 1),
            Err(_) => ParsedRange::Ignored,
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return ParsedRange::Ignored;
    };
    let end = if last.is_empty() {
        len.saturating_sub(1)
    } else if let Ok(end) = last.parse::<u64>() {
        if start > end {
            return ParsedRange::Ignored;
        }
        end
    } else {
        return ParsedRange::Ignored;
    };
    if len == 0 || start >= len {
        ParsedRange::Unsatisfiable
    } else {
        ParsedRange::Satisfiable(start, end.min(len - 1))
    }
}

fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, Value) {
    log_error!("media request failed: {e}");
    err_json(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
}

fn serve_text_blocking(path: &str, roots: &MediaRoots) -> Result<Value, (StatusCode, Value)> {
    let full = resolve_allowed_path(path, roots)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    let name = path_file_name_string(&full);
    if media_type_for_file(&name) != Some("text") {
        return Err(err_json(StatusCode::BAD_REQUEST, "not a text media file"));
    }
    let file = std::fs::File::open(&full).map_err(internal)?;
    let size = file.metadata().map_err(internal)?.len();
    let mut body = Vec::with_capacity(size.min(TEXT_PREVIEW_MAX_BYTES + 1) as usize);
    file.take(TEXT_PREVIEW_MAX_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(internal)?;
    let truncated = body.len() as u64 > TEXT_PREVIEW_MAX_BYTES;
    body.truncate(TEXT_PREVIEW_MAX_BYTES as usize);
    Ok(json!({
        "content": String::from_utf8_lossy(&body),
        "truncated": truncated,
        "size": size,
    }))
}

pub async fn serve_text(path: &str, roots: &MediaRoots) -> Result<Value, (StatusCode, Value)> {
    serve_text_offloaded(path, roots).await
}

fn path_variants(path: &str, full: &Path, roots: &MediaRoots) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |cand: String| {
        if !cand.is_empty() && !out.iter().any(|v| v == &cand) {
            out.push(cand);
        }
    };
    let full_raw = full.to_string_lossy().into_owned();
    let full_norm = normalize_slashes(&full_raw);
    let path_norm = normalize_slashes(path);
    for c in [
        path.to_string(),
        full_raw,
        path_norm.clone(),
        full_norm.clone(),
    ] {
        push(c);
    }
    for (i, virtual_root) in roots.roots.iter().enumerate() {
        let virt = normalize_slashes(virtual_root)
            .trim_end_matches('/')
            .to_string();
        let Some(real_raw) = roots.real_root_at(i) else {
            continue;
        };
        let real = normalize_slashes(real_raw)
            .trim_end_matches('/')
            .to_string();
        if virt.is_empty() || real.is_empty() || virt == real {
            continue;
        }
        if let Some(suffix) = full_norm.strip_prefix(&real).filter(|s| s.starts_with('/')) {
            push(format!("{virt}{suffix}"));
        }
        if let Some(suffix) = path_norm.strip_prefix(&virt).filter(|s| s.starts_with('/')) {
            push(format!("{real}{suffix}"));
        }
    }
    out
}

/// Enforce server-side SFW privacy filtering on a media path and all root variants.
pub fn check_media_path_sfw(
    conn: &rusqlite::Connection,
    path: &str,
    roots: &MediaRoots,
) -> std::result::Result<(), (StatusCode, Value)> {
    let settings = crate::sfw_filter::load_sfw_settings(conn).map_err(internal)?;
    if !settings.enabled {
        return Ok(());
    }
    let check_one = |p: &str| -> std::result::Result<(), (StatusCode, Value)> {
        if !crate::sfw_filter::check_path_allowed_in_sfw(conn, p).map_err(internal)? {
            return Err(err_json(
                StatusCode::FORBIDDEN,
                "item is hidden by SFW safety mode",
            ));
        }
        Ok(())
    };
    check_one(path)?;
    if let Ok(full) = resolve_allowed_path(path, roots) {
        for variant in path_variants(path, &full, roots) {
            if variant != path {
                check_one(&variant)?;
            }
        }
    }
    Ok(())
}

fn lookup_active_item_id(conn: &rusqlite::Connection, variants: &[String]) -> Result<Option<i64>> {
    if variants.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT id FROM items WHERE missing=0 AND file_path IN ({}) LIMIT 1",
        sql_placeholders(variants.len())
    );
    Ok(query_opt_val(
        conn,
        &sql,
        rusqlite::params_from_iter(variants.iter()),
    )?)
}

#[path = "media_serve_recycle.rs"]
mod recycle_ops;

#[path = "media_serve_video.rs"]
mod video_ops;

pub(crate) use recycle_ops::*;
pub use recycle_ops::{
    delete_folder_to_recycle, delete_item_to_recycle, delete_item_to_recycle_with_ctx,
    delete_to_recycle,
};
pub(crate) use video_ops::*;
pub use video_ops::{
    content_hash_allowed, get_video_stream_info, preview_jpeg_allowed, preview_webp_allowed,
    serve_file_response_offloaded, serve_text_offloaded, serve_transcoded_hls,
    serve_transcoded_hls_segment, serve_video_compatible, serve_video_hls, serve_video_subtitle,
    start_video_transcode, validate_video_frame_timestamp, video_frame_jpeg,
    video_transcode_status,
};

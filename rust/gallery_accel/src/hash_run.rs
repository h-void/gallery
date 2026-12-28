//! In-process hash batch (replaces residual `hash_worker.run_hash_batch`).

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use crate::content_hash::{hash_file_with_buf, DEFAULT_HASH_BUFFER_SIZE};
use crate::db::{env_parse, now_unix_secs, query_vec, query_vec_cached, table_exists};
use crate::db_housekeeping::run_housekeeping_batch;
use crate::fs_util::file_identity_i64;
use crate::link_index::{is_link_source_file, reindex_scanned_items_links};
use crate::media_roots::{authorized_media_path, MediaRoots};
use crate::product_ui::auto_resolve_move_candidates_with_roots;
use crate::scan_candidates_write::resolve_scan_candidate_response_with_roots;

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Rotation point for the historical-candidate resolution phase.
///
/// That phase selects rows that are already hashed but not yet resolved, and a
/// row it leaves in `waiting_hash` stays selectable. Without a cursor the
/// lowest ids were retried on every tick and everything behind them starved.
static HISTORY_CURSOR: AtomicI64 = AtomicI64::new(0);

/// The queue used to select its batch with
/// `ORDER BY (hash_status = 'error') ASC, id LIMIT ?`. That expression cannot be
/// served by an index, so SQLite materialised and sorted the entire waiting set
/// before applying `LIMIT`: on a 100k-row pending backlog a `LIMIT 1` cost
/// 1,200,048 VM instructions and 11ms, against 13 instructions for a plain
/// `hash_status = 'pending' ORDER BY id LIMIT 1` over the same index.
///
/// The batch is now assembled from bounded, index-ordered lookups that are
/// merged in memory. One lookup per leading-index-column value keeps every scan
/// a range scan on `idx_items_hash_queue(missing, hash_status, id)` /
/// `idx_scan_candidates_hash_queue(status, hash_status, id)`, and the merge
/// reproduces the old order exactly because each stream is already sorted by id.
///
/// `filters` are complete equality fragments covering the leading index
/// columns. They are built from string literals in this module only; nothing
/// from a request or a row ever reaches them.
const QUEUED_HASH_ROW_COLUMNS: &str =
    "id, file_path, file_size, file_mtime, st_dev, st_ino, content_hash, hash_status";

struct QueuedHashRow {
    id: i64,
    file_path: String,
    file_size: i64,
    file_mtime: f64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    content_hash: String,
    hash_status: String,
}

fn read_queued_hash_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueuedHashRow> {
    Ok(QueuedHashRow {
        id: row.get(0)?,
        file_path: row.get(1)?,
        file_size: row.get(2)?,
        file_mtime: row.get(3)?,
        st_dev: row.get(4)?,
        st_ino: row.get(5)?,
        content_hash: row.get(6)?,
        hash_status: row.get(7)?,
    })
}

fn select_queue_rows(
    conn: &Connection,
    table: &str,
    extra: &str,
    filters: &[&str],
    limit: i64,
) -> Result<Vec<QueuedHashRow>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let mut rows: Vec<QueuedHashRow> = Vec::new();
    for filter in filters {
        let sql = format!(
            "SELECT {QUEUED_HASH_ROW_COLUMNS} FROM {table} WHERE {filter} {extra} ORDER BY id LIMIT ?1"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        rows.extend(
            stmt.query_map(params![limit], read_queued_hash_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    rows.sort_unstable_by_key(|row| row.id);
    rows.dedup_by_key(|row| row.id);
    rows.truncate(limit as usize);
    Ok(rows)
}

/// Cursor value that starts a sweep from the lowest id.
const ERROR_CURSOR_START: i64 = i64::MIN;

/// Consecutive failures a row may accumulate before its retries are spaced out.
/// The first attempts stay immediate, so a transient I/O error is not delayed;
/// only a row that keeps failing is backed off.
const ERROR_BACKOFF_AFTER_FAILURES: u32 = 3;
const ERROR_BACKOFF_BASE: Duration = Duration::from_secs(30);
const ERROR_BACKOFF_MAX: Duration = Duration::from_secs(3600);

/// Upper bound on the ledger's size.
///
/// A row keeps its failure count while fewer than `ERROR_LEDGER_CAPACITY` other rows fail
/// between attempts. The ledger enforces a strict hard cap: expired backoffs are pruned first,
/// and any remaining excess entries are evicted by earliest retry time (`next_at`), keeping
/// memory strictly bounded.
///
/// Under baseline defaults (500 items per batch, 30s interval), a single-phase sweep of
/// 65,536 entries corresponds to approximately
/// `ERROR_LEDGER_CAPACITY / ERROR_ROTATION_BATCH * ERROR_ROTATION_INTERVAL_SECS`
/// (65,536 / 500 * 30s ≈ 66 minutes), which exceeds `ERROR_BACKOFF_MAX` (60 minutes).
/// In production, `HASH_INTERVAL` is configurable and `items`/`scan_candidates` share this ledger
/// while querying batches independently, so this rotation duration is a baseline dimensioning heuristic.
///
/// Resident memory is strictly bounded by this many entries, about 4 MB at ~56 bytes each.
const ERROR_LEDGER_CAPACITY: usize = 65_536;

#[derive(Default)]
struct ErrorRetryState {
    /// `(table, id)` -> consecutive failures and the earliest next attempt.
    failures: HashMap<(&'static str, i64), (u32, Instant)>,
    /// `table` -> id the error phase stopped at. `ERROR_CURSOR_START` means the
    /// next sweep starts from the lowest id.
    cursors: HashMap<&'static str, i64>,
}

/// In-process retry ledger for the error phase of the hash queue.
///
/// The error phase used to take the lowest `limit` ids on every tick. When more
/// rows were failing than a batch could hold, those low ids occupied the phase
/// forever and a high id that had since recovered was never reached — the
/// pending-first ordering only stops errors from blocking *pending* rows, not
/// other errors. The ledger fixes that without persisting anything:
///
/// * a cursor continues the error phase after the last id it selected, and wraps
///   back to the lowest id once the sweep reaches the end, so every error row is
///   reached within `ceil(error_rows / limit)` ticks;
/// * a bounded exponential backoff spaces out the retries of rows that keep
///   failing, so a permanently broken file stops being re-read every tick.
///
/// The two mechanisms overlap deliberately. A row's backoff only survives while
/// the failing set fits inside [`ERROR_LEDGER_CAPACITY`]; past that the sweep is
/// what spaces the retries, and the capacity is sized so that the sweep over a
/// full ledger is already slower than the backoff ceiling. See the capacity's
/// own documentation for the arithmetic.
///
/// Nothing here survives a restart, and that is the intended behaviour: after a
/// restart every error row is retried once more.
struct ErrorRetryLedger {
    /// Entries the ledger may hold. A field rather than a bare constant so the
    /// boundary can be driven directly by tests, the same way
    /// `HashCommitBudget` is a value.
    capacity: usize,
    state: Mutex<ErrorRetryState>,
}

impl Default for ErrorRetryLedger {
    fn default() -> Self {
        Self::with_capacity(ERROR_LEDGER_CAPACITY)
    }
}

impl ErrorRetryLedger {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(ErrorRetryState::default()),
        }
    }

    fn cursor(&self, table: &'static str) -> i64 {
        self.lock()
            .cursors
            .get(table)
            .copied()
            .unwrap_or(ERROR_CURSOR_START)
    }

    fn advance_cursor(&self, table: &'static str, id: i64) {
        self.lock().cursors.insert(table, id);
    }

    fn is_backed_off(&self, table: &'static str, id: i64) -> bool {
        match self.lock().failures.get(&(table, id)) {
            Some((_, next_at)) => *next_at > Instant::now(),
            None => false,
        }
    }

    fn note_failure(&self, table: &'static str, id: i64) {
        let mut state = self.lock();
        let entry = state
            .failures
            .entry((table, id))
            .or_insert((0, Instant::now()));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = Instant::now() + backoff_for(entry.0);
        if state.failures.len() > self.capacity {
            // Entries whose backoff has already expired carry no future
            // information, so they are the ones to drop first. The row this call just
            // recorded is exempt: its entry is the one that pushed the map over
            // the bound, and dropping it would throw away a failure count that
            // was earned a moment ago — a row could then never accumulate the
            // `ERROR_BACKOFF_AFTER_FAILURES` it needs to earn a backoff at all.
            let keep = (table, id);
            let now = Instant::now();
            state
                .failures
                .retain(|key, (_, next_at)| *key == keep || *next_at > now);
            if state.failures.len() > self.capacity {
                if self.capacity == 0 {
                    state.failures.clear();
                } else {
                    let excess = state.failures.len() - self.capacity;
                    let mut evict_candidates: Vec<((&'static str, i64), Instant)> = state
                        .failures
                        .iter()
                        .filter(|(&key, _)| key != keep)
                        .map(|(&key, (_, next_at))| (key, *next_at))
                        .collect();
                    evict_candidates.sort_by_key(|&(_, next_at)| next_at);
                    for (key, _) in evict_candidates.into_iter().take(excess) {
                        state.failures.remove(&key);
                    }
                }
            }
        }
    }

    /// A row that stopped failing must not carry a stale backoff into its next
    /// real failure, so the entry is dropped rather than merely reset.
    fn note_success(&self, table: &'static str, id: i64) {
        self.lock().failures.remove(&(table, id));
    }

    fn lock(&self) -> MutexGuard<'_, ErrorRetryState> {
        lock_unpoison(&self.state)
    }
}

fn backoff_for(failures: u32) -> Duration {
    if failures < ERROR_BACKOFF_AFTER_FAILURES {
        return Duration::ZERO;
    }
    let steps = (failures - ERROR_BACKOFF_AFTER_FAILURES).min(16);
    ERROR_BACKOFF_BASE
        .saturating_mul(1u32 << steps)
        .min(ERROR_BACKOFF_MAX)
}

fn error_retry_ledger(conn: &Connection) -> Option<&'static ErrorRetryLedger> {
    static LEDGERS: OnceLock<Mutex<HashMap<String, &'static ErrorRetryLedger>>> = OnceLock::new();
    let file: String = conn
        .query_row("PRAGMA database_list", [], |row| row.get(2))
        .ok()?;
    if file.is_empty() {
        return None;
    }
    let mut ledgers = lock_unpoison(LEDGERS.get_or_init(|| Mutex::new(HashMap::new())));
    Some(
        ledgers
            .entry(file)
            .or_insert_with(|| Box::leak(Box::new(ErrorRetryLedger::default()))),
    )
}

/// Pick error rows for this batch, continuing the sweep and skipping rows that
/// are still inside their backoff window.
///
/// The sweep is what guarantees progress for a high id behind a wall of failing
/// low ids. The budget is a maximum rather than a quota: a tick whose whole
/// window is backed off simply does no error work and lets the pending phase
/// keep the batch.
#[allow(clippy::too_many_arguments)]
fn select_error_items<T, F>(
    conn: &Connection,
    table: &'static str,
    columns: &str,
    extra: &str,
    filters: &[&str],
    limit: i64,
    ledger: Option<&'static ErrorRetryLedger>,
    mut map_row: F,
    id_of: fn(&T) -> i64,
) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let cursor = ledger.map_or(ERROR_CURSOR_START, |ledger| ledger.cursor(table));
    let mut items: Vec<T> = Vec::new();
    // "Exhausted" means every lookup ran out of rows, which is the signal that
    // the sweep has reached the end of the error range and must restart.
    let mut exhausted = true;
    for filter in filters {
        let sql = format!(
            "SELECT {columns} FROM {table} WHERE {filter} {extra} AND id > ?1 ORDER BY id LIMIT ?2"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let stream: Vec<T> = stmt
            .query_map(params![cursor, limit + 1], &mut map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if stream.len() as i64 > limit {
            exhausted = false;
        }
        items.extend(stream);
    }
    items.sort_unstable_by_key(id_of);
    items.dedup_by_key(|item| id_of(item));
    let has_remaining = items.len() > limit as usize || !exhausted;
    items.truncate(limit as usize);

    let selected = match ledger {
        None => items,
        Some(ledger) => {
            let last_id = items.last().map(id_of);
            let selected: Vec<T> = items
                .into_iter()
                .filter(|item| !ledger.is_backed_off(table, id_of(item)))
                .collect();
            match last_id {
                Some(last) if has_remaining => ledger.advance_cursor(table, last),
                // The sweep reached the end of the range: restart from the
                // lowest id so a low-id failure cannot own the phase forever.
                _ => ledger.advance_cursor(table, ERROR_CURSOR_START),
            }
            selected
        }
    };
    Ok(selected)
}

fn select_error_rows(
    conn: &Connection,
    table: &'static str,
    extra: &str,
    filters: &[&str],
    limit: i64,
    ledger: Option<&'static ErrorRetryLedger>,
) -> Result<Vec<QueuedHashRow>> {
    select_error_items(
        conn,
        table,
        QUEUED_HASH_ROW_COLUMNS,
        extra,
        filters,
        limit,
        ledger,
        read_queued_hash_row,
        |row| row.id,
    )
}

/// Per-worker read buffer cap (256 KiB). Bounded across persistent workers
/// (<= 4 MiB at 16 workers), fitting comfortably in L2 cache while avoiding
/// repeated large buffer allocations and page faults across batches.
const PARALLEL_HASH_WORKER_BUF_BYTES: usize = DEFAULT_HASH_BUFFER_SIZE;
const MAX_HASH_CONCURRENCY: usize = 32;
pub const MAX_HASH_MBPS: u64 = 100_000;
const HASH_MBPS_UNSET: u64 = u64::MAX;

static RUNTIME_HASH_MAX_MBPS: AtomicU64 = AtomicU64::new(HASH_MBPS_UNSET);

#[cfg(target_os = "linux")]
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
#[cfg(target_os = "linux")]
const IOPRIO_CLASS_SHIFT: u32 = 13;
#[cfg(target_os = "linux")]
const IOPRIO_CLASS_IDLE: u32 = 3;

/// Best-effort request to put the current thread into Linux `IOPRIO_CLASS_IDLE`
/// so background hashing and scanning yield NAS disk I/O to interactive traffic.
/// Silently ignored on non-Linux hosts or when blocked by container seccomp.
pub fn set_thread_io_priority_idle() -> bool {
    #[cfg(target_os = "linux")]
    {
        let ioprio = (IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT) as libc::c_int;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_int,
                ioprio,
            )
        };
        rc == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// RAII guard that lowers the calling thread's I/O scheduling class to
/// `IOPRIO_CLASS_IDLE` on Linux and restores the previous class on drop.
/// Safe to use on Tokio's shared blocking thread pool.
pub struct IoPriorityIdleGuard {
    #[cfg(target_os = "linux")]
    previous: Option<libc::c_int>,
}

impl IoPriorityIdleGuard {
    pub fn enter() -> Self {
        #[cfg(target_os = "linux")]
        {
            let prev = unsafe {
                libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0 as libc::c_int)
            };
            let applied = set_thread_io_priority_idle();
            let previous = if applied && prev >= 0 {
                Some(prev as libc::c_int)
            } else {
                None
            };
            Self { previous }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }
}

impl Drop for IoPriorityIdleGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(prev) = self.previous {
            unsafe {
                let _ = libc::syscall(
                    libc::SYS_ioprio_set,
                    IOPRIO_WHO_PROCESS,
                    0 as libc::c_int,
                    prev,
                );
            }
        }
    }
}

/// Read default `hash_max_mbps` from `HASH_MAX_MBPS` (or `GALLERY_HASH_MAX_MBPS`).
pub fn env_hash_max_mbps() -> u64 {
    std::env::var("HASH_MAX_MBPS")
        .ok()
        .or_else(|| std::env::var("GALLERY_HASH_MAX_MBPS").ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|value| value.min(MAX_HASH_MBPS))
        .unwrap_or(0)
}

/// Update the process-wide runtime hash I/O cap (in MiB/s; 0 = unlimited).
pub fn set_runtime_hash_max_mbps(mbps: u64) {
    RUNTIME_HASH_MAX_MBPS.store(mbps.min(MAX_HASH_MBPS), Ordering::Relaxed);
}

/// Current effective hash I/O cap (in MiB/s; 0 = unlimited).
pub fn effective_hash_max_mbps() -> u64 {
    let stored = RUNTIME_HASH_MAX_MBPS.load(Ordering::Relaxed);
    if stored != HASH_MBPS_UNSET {
        stored
    } else {
        env_hash_max_mbps()
    }
}

struct TokenBucketInner {
    tokens: f64,
    last_refill: Instant,
}

/// Thread-safe byte token bucket shared across parallel BLAKE3 hash workers.
///
/// Uses debt-based reservation so concurrent workers release the mutex before
/// sleeping and total aggregate throughput stays bounded by `bytes_per_sec`.
pub struct ByteTokenBucket {
    bytes_per_sec: f64,
    capacity: f64,
    state: Mutex<TokenBucketInner>,
}

impl ByteTokenBucket {
    pub fn from_mbps(max_mbps: u64) -> Option<Self> {
        if max_mbps == 0 {
            return None;
        }
        let bytes_per_sec = max_mbps.min(MAX_HASH_MBPS).saturating_mul(1024 * 1024);
        Some(Self::new(bytes_per_sec))
    }

    pub fn new(bytes_per_sec: u64) -> Self {
        Self::new_at(bytes_per_sec, Instant::now())
    }

    pub fn new_at(bytes_per_sec: u64, now: Instant) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        // Allow up to 250ms burst (clamped within [16 KiB, 4 MiB] and <= 1s rate).
        let capacity = (rate * 0.25)
            .clamp(16.0 * 1024.0, 4.0 * 1024.0 * 1024.0)
            .min(rate);
        Self {
            bytes_per_sec: rate,
            capacity,
            state: Mutex::new(TokenBucketInner {
                tokens: capacity,
                last_refill: now,
            }),
        }
    }

    /// Reserve `bytes` at `now` and return how long the caller must wait to
    /// stay within the configured byte rate.
    pub fn reserve_delay_at(&self, bytes: usize, now: Instant) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let mut inner = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let elapsed = now
            .saturating_duration_since(inner.last_refill)
            .as_secs_f64();
        inner.tokens = (inner.tokens + elapsed * self.bytes_per_sec).min(self.capacity);
        inner.last_refill = now;
        inner.tokens -= bytes as f64;
        if inner.tokens < 0.0 {
            Duration::from_secs_f64((-inner.tokens) / self.bytes_per_sec)
        } else {
            Duration::ZERO
        }
    }

    /// Cap each read chunk so low throughput limits pace smoothly instead of
    /// bursting a full 256 KiB read at once.
    pub fn chunk_limit(&self, buf_len: usize) -> usize {
        let slice = (self.bytes_per_sec / 8.0) as usize;
        slice.clamp(16 * 1024, buf_len.max(1)).min(buf_len.max(1))
    }

    /// Consume `bytes` and sleep for any required pacing interval, exiting
    /// promptly if `cancel` is signalled.
    pub fn consume(&self, bytes: usize, cancel: Option<&AtomicBool>) {
        let delay = self.reserve_delay_at(bytes, Instant::now());
        if delay.is_zero() {
            return;
        }
        let deadline = Instant::now() + delay;
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }
}

/// Stream a file through BLAKE3, pacing reads through `throttle` when set.
pub fn hash_file_with_buf_throttled(
    path: &Path,
    buf: &mut [u8],
    throttle: Option<&ByteTokenBucket>,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    let Some(bucket) = throttle else {
        return hash_file_with_buf(path, buf);
    };
    assert!(!buf.is_empty(), "hash buffer must not be empty");
    let read_len = bucket.chunk_limit(buf.len());
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open file for hashing: {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            anyhow::bail!("hash batch cancelled");
        }
        let read = file
            .read(&mut buf[..read_len])
            .with_context(|| format!("read file for hashing: {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        bucket.consume(read, cancel);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_worker_concurrency() -> usize {
    let default = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 24);
    std::env::var("HASH_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
        .clamp(1, MAX_HASH_CONCURRENCY)
}

#[derive(Clone)]
struct HashJobRow {
    file_path: String,
    file_size: i64,
    file_mtime: f64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
}

struct HashJob {
    rows: Vec<HashJobRow>,
    roots: MediaRoots,
    throttle: Option<Arc<ByteTokenBucket>>,
    next_idx: AtomicUsize,
    cancel: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<(usize, RowHashTaskResult)>>>,
    done_lock: Mutex<usize>, // number of workers currently executing this job
    done_cv: Condvar,
}

impl HashJob {
    fn send(&self, item: (usize, RowHashTaskResult)) -> bool {
        lock_unpoison(&self.tx)
            .as_ref()
            .is_some_and(|tx| tx.send(item).is_ok())
    }

    fn close_sender(&self) {
        *lock_unpoison(&self.tx) = None;
    }

    fn worker_enter(&self) {
        *lock_unpoison(&self.done_lock) += 1;
    }

    fn worker_leave(&self) {
        let mut active = lock_unpoison(&self.done_lock);
        *active = active.saturating_sub(1);
        if *active == 0 {
            self.done_cv.notify_all();
        }
    }

    fn wait_all_workers_finished(&self) {
        let mut active = lock_unpoison(&self.done_lock);
        while *active > 0 {
            active = self
                .done_cv
                .wait(active)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct PoolShared {
    generation: u64,
    active_job: Option<Arc<HashJob>>,
    max_workers: usize,
}

/// Persistent bounded thread pool for parallel BLAKE3 hashing.
///
/// Reuses worker threads and per-worker 256 KiB read buffers across batches to
/// eliminate per-tick OS thread creation and repeated zero-fill page faults,
/// while strictly bounding memory and draining active workers before returning.
struct HashWorkerPool {
    submit_lock: Mutex<()>,
    state: Arc<(Mutex<PoolShared>, Condvar)>,
    worker_count: usize,
}

impl HashWorkerPool {
    fn new(worker_count: usize) -> Self {
        let state = Arc::new((
            Mutex::new(PoolShared {
                generation: 0,
                active_job: None,
                max_workers: 0,
            }),
            Condvar::new(),
        ));
        let mut spawned = 0usize;
        for worker_id in 0..worker_count {
            let shared = Arc::clone(&state);
            let res = std::thread::Builder::new()
                .name(format!("hash-worker-{worker_id}"))
                .spawn(move || {
                    let _ = set_thread_io_priority_idle();
                    let mut buf = vec![0u8; PARALLEL_HASH_WORKER_BUF_BYTES];
                    let mut last_gen = 0u64;
                    loop {
                        let job = {
                            let (lock, cv) = &*shared;
                            let mut guard =
                                lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                            loop {
                                if guard.generation != last_gen {
                                    last_gen = guard.generation;
                                    if worker_id < guard.max_workers {
                                        if let Some(job) = guard.active_job.as_ref() {
                                            job.worker_enter();
                                            break Arc::clone(job);
                                        }
                                    }
                                }
                                guard = cv
                                    .wait(guard)
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                            }
                        };

                        loop {
                            if job.cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = job.next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= job.rows.len() {
                                break;
                            }
                            let res = hash_single_job_row(
                                &job.roots,
                                &job.rows[idx],
                                &mut buf,
                                job.throttle.as_deref(),
                                Some(&job.cancel),
                            );
                            if !job.send((idx, res)) {
                                break;
                            }
                        }
                        job.worker_leave();
                    }
                });
            if res.is_ok() {
                spawned += 1;
            }
        }
        Self {
            submit_lock: Mutex::new(()),
            state,
            worker_count: spawned,
        }
    }

    fn execute<F>(
        &self,
        rows: &[QueuedHashRow],
        roots: &MediaRoots,
        max_workers: usize,
        throttle: Option<Arc<ByteTokenBucket>>,
        mut on_ready: F,
    ) -> Result<()>
    where
        F: FnMut(usize, RowHashTaskResult) -> Result<()>,
    {
        let _submit = self
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let job_rows: Vec<HashJobRow> = rows
            .iter()
            .map(|r| HashJobRow {
                file_path: r.file_path.clone(),
                file_size: r.file_size,
                file_mtime: r.file_mtime,
                st_dev: r.st_dev,
                st_ino: r.st_ino,
            })
            .collect();
        let total = job_rows.len();
        let (tx, rx) = mpsc::channel::<(usize, RowHashTaskResult)>();
        let job = Arc::new(HashJob {
            rows: job_rows,
            roots: roots.clone(),
            throttle,
            next_idx: AtomicUsize::new(0),
            cancel: AtomicBool::new(false),
            tx: Mutex::new(Some(tx)),
            done_lock: Mutex::new(0),
            done_cv: Condvar::new(),
        });

        let active_workers = max_workers.min(self.worker_count).min(total);
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.active_job = Some(Arc::clone(&job));
            guard.max_workers = active_workers;
            guard.generation = guard.generation.wrapping_add(1);
            cv.notify_all();
        }

        let mut ready: BTreeMap<usize, RowHashTaskResult> = BTreeMap::new();
        let mut next_commit = 0usize;
        let mut consumer_err: Option<anyhow::Error> = None;

        while next_commit < total {
            let Ok((idx, res)) = rx.recv() else {
                break;
            };
            ready.insert(idx, res);
            while let Some(item_res) = ready.remove(&next_commit) {
                if let Err(err) = on_ready(next_commit, item_res) {
                    job.cancel.store(true, Ordering::Relaxed);
                    consumer_err = Some(err);
                    break;
                }
                next_commit += 1;
            }
            if consumer_err.is_some() {
                break;
            }
        }

        // Clear active_job BEFORE waiting so no idle worker can start late after we wait.
        job.cancel.store(true, Ordering::Relaxed);
        job.close_sender();
        {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.active_job = None;
            guard.max_workers = 0;
        }
        job.wait_all_workers_finished();

        if let Some(err) = consumer_err {
            return Err(err);
        }
        Ok(())
    }
}

fn global_hash_pool() -> &'static HashWorkerPool {
    static POOL: OnceLock<HashWorkerPool> = OnceLock::new();
    POOL.get_or_init(|| HashWorkerPool::new(hash_worker_concurrency()))
}

/// Hash `path` given an already-collected `before` metadata snapshot so each
/// file pays only two `stat` syscalls (`before` and `after`) instead of four.
fn stable_file_hash_with_meta_buf(
    path: &Path,
    before: &std::fs::Metadata,
    buf: &mut [u8],
    throttle: Option<&ByteTokenBucket>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<(String, std::fs::Metadata)>> {
    if !before.is_file() {
        return Ok(None);
    }
    let digest = hash_file_with_buf_throttled(path, buf, throttle, cancel)?;
    let after = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return Ok(None),
    };
    if !file_metadata_matches(before, &after) {
        return Ok(None);
    }
    Ok(Some((digest, after)))
}

enum RowHashOutcome {
    Unauthorized,
    HashedMatch {
        path: PathBuf,
        digest: String,
        after: std::fs::Metadata,
    },
    HashedDrifted {
        live_size: i64,
        live_mtime: f64,
        live_dev: Option<i64>,
        live_ino: Option<i64>,
    },
    Missing,
    Error,
}

struct RowHashTaskResult {
    before_len: i64,
    outcome: RowHashOutcome,
}

fn hash_single_job_row(
    roots: &MediaRoots,
    row: &HashJobRow,
    buf: &mut [u8],
    throttle: Option<&ByteTokenBucket>,
    cancel: Option<&AtomicBool>,
) -> RowHashTaskResult {
    hash_single_fields(
        roots,
        &row.file_path,
        row.file_size,
        row.file_mtime,
        row.st_dev,
        row.st_ino,
        buf,
        throttle,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn hash_single_fields(
    roots: &MediaRoots,
    file_path: &str,
    file_size: i64,
    file_mtime: f64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    buf: &mut [u8],
    throttle: Option<&ByteTokenBucket>,
    cancel: Option<&AtomicBool>,
) -> RowHashTaskResult {
    let Ok(path) = authorized_media_path(roots, file_path) else {
        return RowHashTaskResult {
            before_len: 0,
            outcome: RowHashOutcome::Unauthorized,
        };
    };
    let before_meta = std::fs::metadata(&path);
    let source_missing = source_is_missing(&before_meta);
    let before_len = before_meta
        .as_ref()
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    let hash_outcome = match before_meta.as_ref() {
        Ok(before) => stable_file_hash_with_meta_buf(&path, before, buf, throttle, cancel),
        Err(_) => Ok(None),
    };
    let outcome = match hash_outcome {
        Ok(Some((digest, after))) => {
            let identity_matches = before_meta.as_ref().ok().is_some_and(|before| {
                file_matches_snapshot(before, file_size, file_mtime, st_dev, st_ino)
            });
            if !identity_matches {
                let (live_size, live_mtime, live_dev, live_ino) = live_snapshot(&after);
                RowHashOutcome::HashedDrifted {
                    live_size,
                    live_mtime,
                    live_dev,
                    live_ino,
                }
            } else {
                RowHashOutcome::HashedMatch {
                    path,
                    digest,
                    after,
                }
            }
        }
        Ok(None) | Err(_) => {
            if source_missing {
                RowHashOutcome::Missing
            } else {
                RowHashOutcome::Error
            }
        }
    };
    RowHashTaskResult {
        before_len,
        outcome,
    }
}

/// Execute filesystem metadata + BLAKE3 hashing across a persistent bounded worker
/// pool while invoking `on_ready` on the calling thread in strictly ascending input
/// index order.
fn hash_rows_parallel_ordered<F>(
    rows: &[QueuedHashRow],
    roots: &MediaRoots,
    throttle: Option<Arc<ByteTokenBucket>>,
    mut on_ready: F,
) -> Result<()>
where
    F: FnMut(usize, RowHashTaskResult) -> Result<()>,
{
    if rows.is_empty() {
        return Ok(());
    }
    let worker_count = hash_worker_concurrency().min(rows.len());
    if worker_count > 1 {
        let pool = global_hash_pool();
        if pool.worker_count > 0 {
            return pool.execute(rows, roots, worker_count, throttle, on_ready);
        }
    }
    let mut buf = vec![0u8; DEFAULT_HASH_BUFFER_SIZE];
    for (idx, row) in rows.iter().enumerate() {
        let res = hash_single_fields(
            roots,
            &row.file_path,
            row.file_size,
            row.file_mtime,
            row.st_dev,
            row.st_ino,
            &mut buf,
            throttle.as_deref(),
            None,
        );
        on_ready(idx, res)?;
    }
    Ok(())
}

/// True only when the source is genuinely absent.
///
/// The hash pipeline used to read every metadata failure as "the file was
/// deleted", so a permission error or a flapping mount mass-marked live rows
/// missing (or dropped live scan candidates). Only `NotFound` means gone;
/// anything else keeps the row retryable, matching the scan pipeline's
/// fails-closed check on unreachable media roots.
fn source_is_missing(metadata: &std::io::Result<std::fs::Metadata>) -> bool {
    matches!(metadata, Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// The guarded write that finalizes one item's hash.
///
/// Every snapshot column is part of the predicate on purpose: the hash was
/// computed outside any transaction, so between reading the row and committing
/// the result the file may have been replaced, moved, or the row may have been
/// re-queued by a rescan. A row that no longer matches is rejected here and
/// stays queued for the next batch instead of being finalized against a stale
/// snapshot.
const ITEM_HASH_SUCCESS_UPDATE: &str = "
    UPDATE items SET content_hash=?, hash_status='done',
     hash_updated_at=strftime('%s','now') WHERE id=? AND missing=0
     AND file_path=?
     AND ((file_size=? AND file_mtime=?) OR (file_size=0 AND file_mtime=0))
     AND (st_dev IS ? OR st_dev=?) AND (st_ino IS ? OR st_ino=?)
     AND content_hash=? AND hash_status=?";

/// Flush thresholds for buffered item hash results.
///
/// These are a value rather than constants so the batch budget can be measured
/// and tested on its own. The whole 500-file batch is deliberately *not* the
/// only boundary: the write lock is held for the duration of a commit, so a
/// batch that always ran to the caller's limit would hold it for as long as a
/// full batch takes. `max_rows: 1` reproduces the per-row autocommit behaviour
/// this replaces, which is what the section 4 measurement compares against.
#[derive(Debug, Clone, Copy)]
pub struct HashCommitBudget {
    /// Buffered rows that trigger a commit.
    pub max_rows: usize,
    /// Media bytes hashed that trigger a commit.
    pub max_bytes: i64,
    /// Age of the oldest buffered row that triggers a commit.
    pub max_wait: Duration,
    /// Flush pending rows before hashing a file at least this large.
    pub large_file_bytes: i64,
}

impl Default for HashCommitBudget {
    fn default() -> Self {
        Self {
            max_rows: 64,
            max_bytes: 1 << 30,
            max_wait: Duration::from_millis(500),
            large_file_bytes: 64 << 20,
        }
    }
}

/// One successful item hash waiting to be persisted.
struct PendingItemHash {
    id: i64,
    digest: String,
    path: String,
    abs_path: PathBuf,
    size: i64,
    mtime: f64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    previous_hash: String,
    previous_status: String,
}

/// Buffers successful item hash results and persists them in one short
/// transaction, instead of one autocommit statement per file.
///
/// The statement itself is unchanged, so the drift guard behaves exactly as it
/// did per row. Only a committed transaction contributes to the done count, and
/// a failed transaction rolls the whole buffer back: that can cost a re-hash,
/// which is allowed, but it can never lose an already-committed result or
/// report a row as done that was not written.
struct ItemHashBatch {
    rows: Vec<PendingItemHash>,
    bytes: i64,
    opened_at: Option<Instant>,
}

impl ItemHashBatch {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            bytes: 0,
            opened_at: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn push(&mut self, row: PendingItemHash, size: i64) {
        if self.opened_at.is_none() {
            self.opened_at = Some(Instant::now());
        }
        self.bytes += size.max(0);
        self.rows.push(row);
    }

    fn budget_reached(&self, budget: &HashCommitBudget) -> bool {
        self.rows.len() >= budget.max_rows
            || self.bytes >= budget.max_bytes
            || self
                .opened_at
                .map(|opened| opened.elapsed() >= budget.max_wait)
                .unwrap_or(false)
    }

    /// Persist every buffered row in one short transaction and return how many
    /// rows the guarded update actually matched.
    ///
    /// The transaction is `DEFERRED` on purpose. Its first statement is the
    /// update, so the write lock is taken at the same moment the per-row
    /// autocommit version took it, and it is simply held until the commit
    /// instead of being released after every file. That keeps the concurrency
    /// contract identical: a rescan can still refresh a row at any point before
    /// its update runs, and the guard then rejects it. `IMMEDIATE` would take
    /// the lock one step earlier, at `BEGIN`, which closes part of that window
    /// and made a concurrent writer fail outright rather than being rejected by
    /// the guard. A deferred transaction whose first access is a write cannot
    /// hit the WAL upgrade failure, because it never reads before writing.
    ///
    /// The buffer is taken before the transaction starts, so a failure leaves
    /// nothing pending and nothing counted.
    fn flush(&mut self, conn: &Connection) -> Result<(usize, Vec<(i64, PathBuf)>)> {
        if self.rows.is_empty() {
            return Ok((0, Vec::new()));
        }
        let rows = std::mem::take(&mut self.rows);
        self.bytes = 0;
        self.opened_at = None;

        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)
            .map_err(|error| anyhow::anyhow!("begin hash result commit: {error}"))?;
        let mut applied = 0usize;
        let mut applied_items = Vec::new();
        {
            // Prepare once per flush (rather than per row via `tx.execute`).
            // Uses `prepare` instead of `prepare_cached` across flushes so
            // SQLite's prepare-time authorizer still runs on subsequent flushes.
            let mut stmt = tx.prepare(ITEM_HASH_SUCCESS_UPDATE)?;
            for row in &rows {
                let changed = stmt.execute(params![
                    row.digest,
                    row.id,
                    row.path,
                    row.size,
                    row.mtime,
                    row.st_dev,
                    row.st_dev,
                    row.st_ino,
                    row.st_ino,
                    row.previous_hash,
                    row.previous_status
                ])?;
                if changed == 1 {
                    applied += 1;
                    applied_items.push((row.id, row.abs_path.clone()));
                }
            }
        }
        tx.commit()?;
        Ok((applied, applied_items))
    }
}

fn maybe_compute_item_phashes(conn: &Connection, hashed_items: &[(i64, PathBuf)]) {
    if hashed_items.is_empty() || !table_exists(conn, "item_perceptual_hashes").unwrap_or(false) {
        return;
    }
    for (item_id, abs_path) in hashed_items {
        let Some(name) = abs_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if crate::media_type::media_type_for_file(name) != Some("image") {
            continue;
        }
        if crate::perceptual_hash::item_has_perceptual_hash(conn, *item_id).unwrap_or(false) {
            continue;
        }
        let _ = crate::perceptual_hash::compute_and_store_item_phash(conn, *item_id, abs_path);
    }
}

/// Runs one hash tick with explicit commit thresholds and optional throughput
/// ceiling in MiB/s (`None` uses the configured runtime/env limit; `Some(0)`
/// runs unlimited).
pub fn run_hash_batch_with_budget_and_mbps(
    conn: &Connection,
    roots: &MediaRoots,
    limit: i64,
    budget: HashCommitBudget,
    max_mbps: Option<u64>,
) -> Result<Value> {
    let limit = limit.clamp(1, crate::MAX_PAGINATION_LIMIT);
    let effective_mbps = max_mbps.unwrap_or_else(effective_hash_max_mbps);
    let throttle = ByteTokenBucket::from_mbps(effective_mbps).map(Arc::new);
    let mut items_done = 0i64;
    let mut cand_done = 0i64;
    let mut resolved = 0i64;
    let mut link_items: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();

    // Hash pending scan candidates first. Errored rows retry only after the
    // pending backlog, so permanently failing low-id rows cannot starve the
    // rest of the queue.
    let ledger = error_retry_ledger(conn);
    const CANDIDATE_MOVE_GUARD: &str = "
        AND NOT EXISTS (
            SELECT 1 FROM move_candidates mc
            WHERE mc.scan_candidate_id = scan_candidates.id
              AND mc.status = 'pending'
        )";
    let mut cand_rows = select_queue_rows(
        conn,
        "scan_candidates",
        CANDIDATE_MOVE_GUARD,
        &[
            "status='pending' AND hash_status='pending'",
            "status='pending' AND hash_status=''",
            "status='candidate' AND hash_status='pending'",
            "status='candidate' AND hash_status=''",
        ],
        limit,
    )?;
    if (cand_rows.len() as i64) < limit {
        cand_rows.extend(select_error_rows(
            conn,
            "scan_candidates",
            CANDIDATE_MOVE_GUARD,
            &[
                "status='pending' AND hash_status='error'",
                "status='candidate' AND hash_status='error'",
            ],
            limit - cand_rows.len() as i64,
            ledger,
        )?);
    }

    hash_rows_parallel_ordered(&cand_rows, roots, throttle.clone(), |idx, task_res| {
        let row = &cand_rows[idx];
        let id = row.id;
        match task_res.outcome {
            RowHashOutcome::Unauthorized | RowHashOutcome::Error => {
                conn.execute(
                    "UPDATE scan_candidates SET hash_status='error'
                     WHERE id=? AND status IN ('pending','candidate')
                       AND COALESCE(hash_status,'') <> 'error'",
                    params![id],
                )?;
                if let Some(ledger) = ledger {
                    ledger.note_failure("scan_candidates", id);
                }
            }
            RowHashOutcome::HashedDrifted {
                live_size,
                live_mtime,
                live_dev,
                live_ino,
            } => {
                conn.execute(
                    "UPDATE scan_candidates
                     SET file_size=?, file_mtime=?, st_dev=?, st_ino=?
                     WHERE id=? AND status IN ('pending','candidate') AND file_path=?
                       AND content_hash=? AND hash_status IN ('pending','error','')",
                    params![
                        live_size,
                        live_mtime,
                        live_dev,
                        live_ino,
                        id,
                        row.file_path,
                        row.content_hash
                    ],
                )?;
                if let Some(ledger) = ledger {
                    ledger.note_success("scan_candidates", id);
                }
            }
            RowHashOutcome::HashedMatch {
                path,
                digest,
                after,
            } => {
                let changed = conn.execute(
                    "UPDATE scan_candidates SET content_hash=?, hash_status='done'
                     WHERE id=? AND status IN ('pending','candidate')
                       AND file_path=?
                       AND ((file_size=? AND file_mtime=?) OR (file_size=0 AND file_mtime=0))
                       AND (st_dev IS ? OR st_dev=?) AND (st_ino IS ? OR st_ino=?)
                       AND content_hash=? AND hash_status=?",
                    params![
                        digest,
                        id,
                        row.file_path,
                        row.file_size,
                        row.file_mtime,
                        row.st_dev,
                        row.st_dev,
                        row.st_ino,
                        row.st_ino,
                        row.content_hash,
                        row.hash_status
                    ],
                )?;
                if changed != 1 {
                    if let Some(ledger) = ledger {
                        ledger.note_success("scan_candidates", id);
                    }
                    return Ok(());
                }
                cand_done += 1;
                if let Some(ledger) = ledger {
                    ledger.note_success("scan_candidates", id);
                }
                let proof = crate::scan_candidates_write::VerifiedCandidateProof::from_metadata(
                    path,
                    &after,
                    Some(digest),
                );
                match crate::scan_candidates_write::resolve_scan_candidate_response_with_proof(
                    conn,
                    roots,
                    id,
                    Some(proof),
                ) {
                    Ok(v) => {
                        if record_resolution(conn, &v, &mut link_items)? {
                            resolved += 1;
                        }
                    }
                    Err(error) => {
                        log_error!("hash: resolve scan candidate {id} failed: {error:#}");
                    }
                }
            }
            RowHashOutcome::Missing => {
                conn.execute(
                    "DELETE FROM scan_candidates
                     WHERE id=?
                       AND status IN ('pending','candidate')
                       AND NOT EXISTS (
                           SELECT 1 FROM move_candidates mc
                           WHERE mc.scan_candidate_id = scan_candidates.id
                             AND mc.status = 'pending'
                       )",
                    params![id],
                )?;
            }
        }
        Ok(())
    })?;

    // Upgrade backlog: candidates that were hashed before the native resolver
    // existed still need the same safety pass. Keep the total candidate work
    // bounded by the caller's batch limit.
    // The candidate queue only selects rows still needing a hash, while the
    // history phase below only selects already-hashed rows needing resolution.
    // They touch disjoint rows, so resolution must keep a *guaranteed* share of
    // the tick instead of being squeezed to zero whenever the candidate backlog
    // fills the budget (which used to starve every done candidate behind a full
    // batch). The two phases still share the caller's batch bound.
    let history_limit = (limit / 2).max(1);
    if history_limit > 0 {
        // An id cursor, because the set is not self-draining: a candidate that
        // resolves to `waiting_hash` keeps `status='pending'` and
        // `hash_status='done'`, so it matches the predicate again next tick. If
        // it can never be hashed (the same-size missing item is unreadable or
        // gone, so its hash stays `error`), it held the `ORDER BY id` head slot
        // forever and every higher id behind it was never resolved.
        let history_sql = "
            SELECT sc.id FROM scan_candidates sc
            WHERE sc.status IN ('pending','candidate')
              AND sc.hash_status = 'done'
              AND sc.id > ?
              AND NOT EXISTS (
                  SELECT 1 FROM move_candidates mc
                  WHERE mc.scan_candidate_id = sc.id AND mc.status = 'pending'
              )
            ORDER BY sc.id LIMIT ?";
        let after_id = HISTORY_CURSOR.load(Ordering::Relaxed);
        let mut ready_ids =
            query_vec(conn, history_sql, params![after_id, history_limit], |row| {
                row.get::<_, i64>(0)
            })?;
        if ready_ids.is_empty() && after_id != 0 {
            ready_ids = query_vec(conn, history_sql, params![0_i64, history_limit], |row| {
                row.get::<_, i64>(0)
            })?;
        }
        if let Some(last) = ready_ids.last() {
            HISTORY_CURSOR.store(*last, Ordering::Relaxed);
        }
        for id in ready_ids {
            match resolve_scan_candidate_response_with_roots(conn, roots, id) {
                Ok(v) => {
                    if record_resolution(conn, &v, &mut link_items)? {
                        resolved += 1;
                    }
                }
                Err(error) => {
                    log_error!("hash: resolve historical scan candidate {id} failed: {error:#}");
                }
            }
        }
    }

    // Successful item hash results are buffered and committed in short
    // transactions; see `ItemHashBatch`. Scan candidates keep their per-row
    // writes because their resolution step is not part of this change.
    let mut batch = ItemHashBatch::new();
    let mut phash_candidates: Vec<(i64, PathBuf)> = Vec::new();

    let mut item_rows = select_queue_rows(
        conn,
        "items",
        "AND missing=0",
        &["hash_status='pending'", "hash_status=''"],
        limit,
    )?;
    if (item_rows.len() as i64) < limit {
        item_rows.extend(select_error_rows(
            conn,
            "items",
            "AND missing=0",
            &["hash_status='error'"],
            limit - item_rows.len() as i64,
            ledger,
        )?);
    }

    hash_rows_parallel_ordered(&item_rows, roots, throttle, |idx, task_res| {
        let row = &item_rows[idx];
        let id = row.id;
        // Preserve large-file flush semantics: buffered rows are committed before
        // incorporating a large file's result into the next batch.
        if !batch.is_empty() && task_res.before_len >= budget.large_file_bytes {
            let (flushed, applied_items) = batch.flush(conn)?;
            items_done += flushed as i64;
            phash_candidates.extend(applied_items);
        }
        match task_res.outcome {
            RowHashOutcome::Unauthorized | RowHashOutcome::Error => {
                conn.execute(
                    "UPDATE items SET hash_status='error'
                     WHERE id=? AND missing=0 AND COALESCE(hash_status,'') <> 'error'",
                    params![id],
                )?;
                if let Some(ledger) = ledger {
                    ledger.note_failure("items", id);
                }
            }
            RowHashOutcome::HashedDrifted {
                live_size,
                live_mtime,
                live_dev,
                live_ino,
            } => {
                conn.execute(
                    "UPDATE items
                     SET file_size=?, file_mtime=?, st_dev=?, st_ino=?
                     WHERE id=? AND missing=0 AND file_path=?
                       AND content_hash=? AND hash_status IN ('pending','error','')",
                    params![
                        live_size,
                        live_mtime,
                        live_dev,
                        live_ino,
                        id,
                        row.file_path,
                        row.content_hash
                    ],
                )?;
                if let Some(ledger) = ledger {
                    ledger.note_success("items", id);
                }
            }
            RowHashOutcome::HashedMatch { path, digest, .. } => {
                let row_size = row.file_size;
                batch.push(
                    PendingItemHash {
                        id,
                        digest,
                        path: row.file_path.clone(),
                        abs_path: path,
                        size: row_size,
                        mtime: row.file_mtime,
                        st_dev: row.st_dev,
                        st_ino: row.st_ino,
                        previous_hash: row.content_hash.clone(),
                        previous_status: row.hash_status.clone(),
                    },
                    row_size,
                );
                if batch.budget_reached(&budget) {
                    let (flushed, applied_items) = batch.flush(conn)?;
                    items_done += flushed as i64;
                    phash_candidates.extend(applied_items);
                }
                if let Some(ledger) = ledger {
                    ledger.note_success("items", id);
                }
            }
            RowHashOutcome::Missing => {
                let changed = conn.execute(
                    "UPDATE items SET missing=1, missing_at=strftime('%s','now')
                     WHERE id=? AND missing=0",
                    params![id],
                )?;
                if changed > 0 {
                    crate::artists::invalidate_artists_cache();
                }
                if let Some(ledger) = ledger {
                    ledger.note_success("items", id);
                }
            }
        }
        Ok(())
    })?;

    // Commit the tail of the buffer before anything downstream reads item hash
    // state: move-candidate resolution, perceptual hashing, and link reindexing
    // all depend on committed rows.
    let (flushed, applied_items) = batch.flush(conn)?;
    items_done += flushed as i64;
    phash_candidates.extend(applied_items);
    maybe_compute_item_phashes(conn, &phash_candidates);

    let move_candidates = auto_resolve_move_candidates_with_roots(conn, roots, limit)?;
    let moves_applied = move_candidates["applied"].as_i64().unwrap_or(0);
    let links = if link_items.is_empty() {
        json!({"ok": true, "artists": 0, "skipped": "no_resolved_text_items"})
    } else {
        reindex_scanned_items_links(conn, roots, &link_items)
            .unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}))
    };

    let now = now_unix_secs();
    let housekeeping = run_housekeeping_batch(
        conn,
        now - 90.0 * 24.0 * 60.0 * 60.0,
        now - 7.0 * 24.0 * 60.0 * 60.0,
        now - 30.0 * 24.0 * 60.0 * 60.0,
        10_000,
    )?;
    // The full-library `hash_status_response` aggregate is deliberately *not*
    // included here. It used to run on every tick including idle ones, where it
    // cost 97-98% of the tick on a 755k-item library, and nothing consumed the
    // counts: the frontend reads them from `GET /api/hash/status`, nothing
    // requests `/api/workers`, and `/api/health` only reads `last.error` while
    // cloning the whole payload into every response. Callers that need real
    // library totals should ask `/api/hash/status` on demand.
    let progress = items_done + cand_done + resolved + moves_applied;
    Ok(json!({
        "ok": true,
        "message": if progress > 0 { "hash_batch_progress" } else { "hash_batch_idle" },
        "items": {"done": items_done},
        "scan_candidates": {"done": cand_done},
        "resolved": resolved,
        "move_candidates": move_candidates,
        "links": links,
        "housekeeping": {
            "missing_items_expired_deleted": housekeeping.missing_items_deleted,
            "missing_items_backup": housekeeping.missing_items_backup,
            "scan_seen_expired_deleted": housekeeping.scan_seen_deleted,
            "scan_candidates_terminal_deleted": housekeeping.scan_candidates_deleted,
        },
    }))
}

fn file_metadata_matches(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && file_identity_i64(before) == file_identity_i64(after)
}

fn live_snapshot(meta: &std::fs::Metadata) -> (i64, f64, Option<i64>, Option<i64>) {
    let mtime = crate::fs_util::metadata_mtime_secs(meta);
    let (dev, ino) = file_identity_i64(meta)
        .map(|(d, i)| (Some(d), Some(i)))
        .unwrap_or((None, None));
    (meta.len() as i64, mtime, dev, ino)
}

use crate::scan::MTIME_REUSE_EPSILON;

fn file_matches_snapshot(
    metadata: &std::fs::Metadata,
    file_size: i64,
    file_mtime: f64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
) -> bool {
    if (file_size != 0 || file_mtime != 0.0)
        && (metadata.len() as i64 != file_size
            || (crate::fs_util::metadata_mtime_secs(metadata) - file_mtime).abs()
                >= MTIME_REUSE_EPSILON)
    {
        return false;
    }
    if let Some((dev, ino)) = file_identity_i64(metadata) {
        if st_dev.is_some_and(|v| v != dev) || st_ino.is_some_and(|v| v != ino) {
            return false;
        }
    }
    true
}

fn record_resolution(
    conn: &Connection,
    response: &Value,
    link_items: &mut BTreeMap<i64, BTreeSet<i64>>,
) -> Result<bool> {
    // `candidate` means the candidate was parked as a move candidate for a
    // human to decide — nothing was resolved. It carries no `item_id`, so it
    // used to fall through to the `else` below and be counted as resolved,
    // reporting a tick that only queued review rows as progress.
    if matches!(
        response.get("action").and_then(|action| action.as_str()),
        Some("missing") | Some("waiting_hash") | Some("no_match") | Some("candidate")
    ) {
        return Ok(false);
    }
    let Some(item_id) = response.get("item_id").and_then(Value::as_i64) else {
        return Ok(true);
    };
    let item = conn
        .query_row(
            "SELECT artist_id, file_name FROM items WHERE id=? AND missing=0",
            params![item_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((artist_id, file_name)) = item {
        if is_link_source_file(&file_name) {
            link_items.entry(artist_id).or_default().insert(item_id);
        }
    }
    Ok(true)
}

pub fn hash_status_response(conn: &Connection) -> Result<Value> {
    let workers = env_parse("HASH_WORKERS", 1i64);
    let interval_secs = std::env::var("HASH_INTERVAL")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0);
    let interval = interval_secs.map(|seconds| seconds as f64).unwrap_or(0.0);
    let batch_size = env_parse("HASH_BATCH_SIZE", crate::MAX_PAGINATION_LIMIT)
        .clamp(1, crate::MAX_PAGINATION_LIMIT);
    Ok(json!({
        "blake3_available": true,
        "workers": workers,
        "blake3_threads": workers,
        "interval": interval,
        "batch_size": batch_size,
        "resolve_batch_size": batch_size,
        "worker": {
            "running": interval_secs.is_some(),
            "thread_alive": interval_secs.is_some(),
            "note": "in-process hash batches via POST /api/hash/run",
        },
        "items": active_items_hash_status_counts(conn)?,
        "scan_candidates": hash_status_counts(
            conn,
            "scan_candidates",
            "status IN ('pending', 'candidate')
             AND NOT EXISTS (
                 SELECT 1 FROM move_candidates mc
                 WHERE mc.scan_candidate_id = scan_candidates.id AND mc.status = 'pending'
             )",
            true,
        )?,
    }))
}

fn empty_hash_counts() -> HashMap<String, i64> {
    HashMap::from([
        ("pending".to_string(), 0i64),
        ("processing".to_string(), 0i64),
        ("done".to_string(), 0i64),
        ("error".to_string(), 0i64),
    ])
}

fn query_hash_group_counts(conn: &Connection, sql: &str) -> Result<Vec<(String, i64)>> {
    query_vec_cached(conn, sql, [], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?
                .unwrap_or_else(|| "pending".to_string()),
            row.get::<_, i64>(1)?,
        ))
    })
}

fn finalize_hash_counts(
    mut counts: HashMap<String, i64>,
    total: i64,
    done_unresolved: i64,
) -> HashMap<String, i64> {
    let remaining = counts.get("pending").unwrap_or(&0)
        + counts.get("processing").unwrap_or(&0)
        + counts.get("error").unwrap_or(&0)
        + done_unresolved;
    counts.insert("total".to_string(), total);
    counts.insert("done_unresolved".to_string(), done_unresolved);
    counts.insert("remaining".to_string(), remaining);
    counts
}

fn active_items_hash_status_counts(conn: &Connection) -> Result<HashMap<String, i64>> {
    let mut counts = empty_hash_counts();
    let mut non_done_total = 0i64;
    for (status, count) in query_hash_group_counts(
        conn,
        "SELECT hash_status, COUNT(*) AS count
         FROM items
         WHERE missing = 0
           AND (hash_status = 'pending' OR hash_status = '' OR hash_status = 'error' OR hash_status = 'processing')
         GROUP BY hash_status",
    )? {
        non_done_total += count;
        *counts.entry(status).or_insert(0) += count;
    }
    let total: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM items WHERE missing = 0")?
        .query_row([], |row| row.get(0))?;
    counts.insert("done".to_string(), (total - non_done_total).max(0));
    Ok(finalize_hash_counts(counts, total, 0))
}

fn hash_status_counts(
    conn: &Connection,
    table: &str,
    where_sql: &str,
    include_done_unresolved: bool,
) -> Result<HashMap<String, i64>> {
    let mut counts = empty_hash_counts();
    let sql = format!(
        "SELECT hash_status, COUNT(*) AS count FROM {table} WHERE {where_sql} GROUP BY hash_status"
    );
    for (status, count) in query_hash_group_counts(conn, &sql)? {
        counts.insert(status, count);
    }
    let total = counts.values().sum();
    let done_unresolved = if include_done_unresolved {
        *counts.get("done").unwrap_or(&0)
    } else {
        0
    };
    Ok(finalize_hash_counts(counts, total, done_unresolved))
}

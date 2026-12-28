use std::cell::Cell;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static DB_WRITE_GENERATION: AtomicU64 = AtomicU64::new(1);

const DIRTY_TX: u8 = 1;
const DIRTY_CONN: u8 = 2;

thread_local! {
    static SUPPRESS_ITEM_COUNT_INVALIDATION: Cell<u32> = const { Cell::new(0) };
}

pub(crate) struct ItemCountInvalidationGuard;

impl Drop for ItemCountInvalidationGuard {
    fn drop(&mut self) {
        SUPPRESS_ITEM_COUNT_INVALIDATION.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
        });
    }
}

/// Temporarily suppress `db_write_generation()` invalidation on the current
/// thread for `items` column writes (such as intrinsic `width`/`height`
/// persistence) that cannot alter any filtered item count.
pub(crate) fn suppress_item_count_invalidation() -> ItemCountInvalidationGuard {
    SUPPRESS_ITEM_COUNT_INVALIDATION.with(|depth| {
        depth.set(depth.get().saturating_add(1));
    });
    ItemCountInvalidationGuard
}

fn item_count_invalidation_suppressed() -> bool {
    SUPPRESS_ITEM_COUNT_INVALIDATION.with(|depth| depth.get() > 0)
}

fn is_item_count_table(table: &str) -> bool {
    matches!(
        table,
        "items"
            | "artists"
            | "tags"
            | "item_tags"
            | "item_favorites"
            | "item_content_ratings"
            | "item_auto_tags"
            | "item_ratings"
            | "pool_items"
            | "tag_aliases"
            | "tag_implications"
    )
}

pub fn db_write_generation() -> u64 {
    {
        DB_WRITE_GENERATION.load(Ordering::Acquire)
    }
}

pub fn bump_db_write_generation() {
    {
        DB_WRITE_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

type EpochCacheMap = std::collections::HashMap<i64, (Value, Instant, u64)>;

/// Process-wide `(key -> Value)` TTL cache invalidated automatically on any
/// `db_write_generation()` bump (bypassed under `#[cfg(test)]`).
pub(crate) struct EpochValueCache {
    inner: std::sync::OnceLock<Mutex<EpochCacheMap>>,
    ttl: Duration,
    max_entries: usize,
}

impl EpochValueCache {
    pub(crate) const fn new(_ttl_secs: u64, _max_entries: usize) -> Self {
        Self {
            inner: std::sync::OnceLock::new(),
            ttl: Duration::from_secs(_ttl_secs),
            max_entries: _max_entries,
        }
    }

    pub(crate) fn get_or_try_insert(
        &self,
        key: i64,
        compute: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        {
            let epoch = db_write_generation();
            let cache = self
                .inner
                .get_or_init(|| Mutex::new(std::collections::HashMap::with_capacity(64)));
            if let Ok(guard) = cache.lock() {
                if let Some((val, cached_at, cached_epoch)) = guard.get(&key) {
                    if *cached_epoch == epoch && cached_at.elapsed() < self.ttl {
                        return Ok(val.clone());
                    }
                }
            }
            let val = compute()?;
            if let Ok(mut guard) = cache.lock() {
                if db_write_generation() == epoch {
                    if guard.len() >= self.max_entries {
                        guard.clear();
                    }
                    guard.insert(key, (val.clone(), Instant::now(), epoch));
                }
            }
            Ok(val)
        }
    }
}

use anyhow::{anyhow, Context, Result};
use axum::http::StatusCode;
use chrono::{TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Row};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Shared HTTP client error carried through `anyhow::Error` and mapped by `route_kit::ApiError`.
#[derive(Debug, Clone)]
pub struct ClientError {
    pub status: StatusCode,
    pub message: String,
}

impl ClientError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }
    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    }
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, message)
    }
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClientError {}

pub(crate) fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn now_unix_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn utc_now_iso() -> String {
    Utc::now().to_rfc3339()
}

pub(crate) fn epoch_to_rfc3339(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let nanos = ((epoch - epoch.floor()).clamp(0.0, 0.999_999) * 1_000_000_000.0) as u32;
    Utc.timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

pub(crate) fn env_bool(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

pub(crate) fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
        .unwrap_or(default)
}

pub fn query_vec<T, P, F>(conn: &Connection, sql: &str, params: P, map: F) -> Result<Vec<T>>
where
    P: Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn query_vec_cached<T, P, F>(
    conn: &Connection,
    sql: &str,
    params: P,
    map: F,
) -> Result<Vec<T>>
where
    P: Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt
        .query_map(params, map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn query_opt<T, P, F>(conn: &Connection, sql: &str, params: P, map: F) -> Result<Option<T>>
where
    P: Params,
    F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
{
    Ok(conn.query_row(sql, params, map).optional()?)
}

pub fn query_scalar<T, P>(conn: &Connection, sql: &str, params: P) -> Result<T>
where
    T: rusqlite::types::FromSql,
    P: Params,
{
    Ok(conn.query_row(sql, params, |row| row.get(0))?)
}

pub fn query_scalar_opt<T, P>(conn: &Connection, sql: &str, params: P) -> Result<Option<T>>
where
    T: rusqlite::types::FromSql,
    P: Params,
{
    Ok(conn.query_row(sql, params, |row| row.get(0)).optional()?)
}

pub(crate) fn sql_placeholders(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(count * 2 - 1);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let mut stmt =
        conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1")?;
    Ok(stmt.query_row([table], |_| Ok(())).optional()?.is_some())
}

pub fn table_exists_bool(conn: &Connection, table: &str) -> bool {
    table_exists(conn, table).unwrap_or(false)
}

pub(crate) fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let table = sql_ident(table);
    query_vec(conn, &format!("PRAGMA table_info({table})"), [], |row| {
        row.get(1)
    })
}

pub(crate) fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    Ok(table_columns(conn, table)?.iter().any(|c| c == column))
}

pub(crate) fn ensure_columns(
    conn: &Connection,
    table: &str,
    columns: &[(&str, &str)],
) -> Result<()> {
    let table = sql_ident(table);
    let existing = table_columns(conn, table)?;
    for (name, def) in columns {
        let col = sql_ident(name);
        if !existing.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])?;
        }
    }
    Ok(())
}

pub(crate) fn ensure_app_settings_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );",
    )?;
    Ok(())
}

pub(crate) fn get_app_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    if !table_exists(conn, "app_settings")? {
        return Ok(None);
    }
    query_scalar_opt(conn, "SELECT value FROM app_settings WHERE key=?1", [key])
}

pub(crate) fn set_app_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    ensure_app_settings_table(conn)?;
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at)
         VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        rusqlite::params![key, value],
    )?;
    Ok(())
}

pub(crate) fn delete_app_setting(conn: &Connection, key: &str) -> Result<()> {
    if table_exists(conn, "app_settings")? {
        conn.execute("DELETE FROM app_settings WHERE key=?1", [key])?;
    }
    Ok(())
}

pub(crate) fn load_json_setting_opt<T: DeserializeOwned>(
    conn: &Connection,
    key: &str,
) -> Result<Option<T>> {
    let Some(raw) = get_app_setting(conn, key)? else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<T>(&raw).ok())
}

pub fn load_json_setting<T: DeserializeOwned + Default>(conn: &Connection, key: &str) -> Result<T> {
    Ok(load_json_setting_opt(conn, key)?.unwrap_or_default())
}

pub fn save_json_setting<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    set_app_setting(conn, key, &serde_json::to_string(value)?)
}

pub(crate) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}
use crate::natural_sort::natural_compare;

/// Hard cap for SQLite connection pool size (plan: limit pool).
const MAX_POOL_SIZE: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct DbConfig {
    pub read_only: bool,
    pub pool_size: usize,
}

#[derive(Debug)]
pub struct DbPool {
    db_path: PathBuf,
    config: DbConfig,
    conns: Mutex<PoolState>,
    available: Condvar,
}

#[derive(Debug)]
struct PoolEntry {
    conn: Connection,
    dirty_flags: Arc<AtomicU8>,
}

#[derive(Debug)]
struct PoolState {
    idle: Vec<PoolEntry>,
    /// Total live connections (idle + checked out). Never exceeds
    /// `config.pool_size`, so a request burst cannot grow the pool without
    /// bound and re-run WAL PRAGMAs per open.
    live: usize,
}

fn pool_acquire_timeout() -> Duration {
    Duration::from_millis(env_parse("DB_POOL_ACQUIRE_TIMEOUT_MS", 10_000u64))
}

pub struct PooledConn {
    pool: Arc<DbPool>,
    conn: Option<Connection>,
    dirty_flags: Arc<AtomicU8>,
}
pub fn env_db_path() -> PathBuf {
    if let Ok(path) = env::var("GALLERY_ACCEL_DB_PATH") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    let data_dir = env::var("DATA_DIR").unwrap_or_else(|_| "data".to_string());
    Path::new(&data_dir).join("gallery.db")
}

/// Monotonic schema version stamped into `PRAGMA user_version` after all
/// writable startup `ensure_*` migrations succeed. Bump when adding or
/// altering startup tables, columns, indexes, or one-time migrations.
pub(crate) const GALLERY_SCHEMA_VERSION: i64 = 1;

const SCHEMA_FAST_PATH_SENTINELS: &[&str] = &[
    "artists",                  // ensure_product_schema (core)
    "items",                    // ensure_product_schema (core)
    "artist_item_counts",       // ensure_product_schema -> ensure_query_acceleration_schema
    "artist_profile_links",     // ensure_artist_profile_links_schema
    "artist_link_documents",    // ensure_link_schema
    "artist_archive_passwords", // ensure_archive_password_schema
    "download_publish_jobs",    // ensure_ingest_publish_schema
    "netdisk_bridge_commands",  // ensure_netdisk_bridge_schema
    "kemono_subscriptions",     // ensure_pawchive_schema
    "content_groups",           // ensure_content_group_schema
    "item_perceptual_hashes",   // ensure_phash_tables
    "item_metadata",            // ensure_metadata_tables
    "item_content_ratings",     // ensure_ai_sfw_tables
    "agent_approval_queue",     // ensure_mcp_approval_tables
    "tag_aliases",              // ensure_taxonomy_pools_tables
    "artist_covers",            // ensure_ops_analytics_tables
    "aria2_bridge_tasks",       // ensure_bridge_tables
    "folder_rename_audit_log",  // ensure_organize_extra_tables
    "scan_state",               // ensure_scan_state
];

pub(crate) fn begin_immediate_tx(conn: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
}

pub(crate) fn in_immediate_tx<T>(
    conn: &Connection,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let tx = begin_immediate_tx(conn)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

fn schema_fast_path_ready(conn: &Connection) -> bool {
    let user_version: i64 = match conn.pragma_query_value(None, "user_version", |row| row.get(0)) {
        Ok(version) => version,
        Err(_) => return false,
    };
    if user_version != GALLERY_SCHEMA_VERSION {
        return false;
    }
    let placeholders = sql_placeholders(SCHEMA_FAST_PATH_SENTINELS.len());
    let sql = format!(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ({placeholders})"
    );
    let present: i64 = match conn.query_row(
        &sql,
        rusqlite::params_from_iter(SCHEMA_FAST_PATH_SENTINELS.iter().copied()),
        |row| row.get(0),
    ) {
        Ok(count) => count,
        Err(_) => return false,
    };
    present as usize == SCHEMA_FAST_PATH_SENTINELS.len()
}

fn ensure_writable_startup_schema(conn: &Connection, fresh_database: bool) -> Result<()> {
    if !fresh_database && schema_fast_path_ready(conn) {
        return Ok(());
    }
    ensure_product_schema(conn, fresh_database)?;
    crate::artist_profile_links::ensure_artist_profile_links_schema(conn)?;
    crate::link_index::ensure_link_schema(conn)?;
    crate::archive_ops::ensure_archive_password_schema(conn)?;
    crate::ingest_publish::ensure_ingest_publish_schema(conn)?;
    crate::netdisk::ensure_netdisk_bridge_schema(conn)?;
    crate::pawchive::ensure_pawchive_schema(conn)?;
    // The content-group ledger is read on the read-only path (the panel
    // and the pairing preview), so the tables have to exist before any
    // reader looks for them. The writers self-ensure as well; this is
    // what makes a read of a never-grouped library an empty answer
    // instead of "no such table".
    crate::pawchive_groups::ensure_content_group_schema(conn)?;
    crate::perceptual_hash::ensure_phash_tables(conn)?;
    crate::metadata_store::ensure_metadata_tables(conn)?;
    crate::sfw_filter::ensure_ai_sfw_tables(conn)?;
    crate::mcp_schema::ensure_mcp_approval_tables(conn)?;
    crate::tag_taxonomy::ensure_taxonomy_pools_tables(conn)?;
    crate::db_ops_analytics::ensure_ops_analytics_tables(conn)?;
    crate::ingest_clipper::ensure_bridge_tables(conn)?;
    crate::organize_primitives::ensure_organize_extra_tables(conn)?;
    // A legacy database keeps its old scan_state shape (no stable
    // per-run scan_id) until some scan happens to write it. Migrate
    // at writable startup so health, /api/scan/state, WebSocket
    // polling, and idle workers can read the schema immediately.
    crate::scan::ensure_scan_state(conn).context("writable startup scan_state migration failed")?;
    let current_version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("read SQLite user_version")?;
    if current_version < GALLERY_SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", GALLERY_SCHEMA_VERSION)
            .context("update SQLite user_version")?;
    }
    Ok(())
}

impl DbPool {
    pub fn new(db_path: PathBuf, size: usize) -> Result<Self> {
        Self::with_config(
            db_path,
            DbConfig {
                read_only: true,
                pool_size: size,
            },
        )
    }

    pub fn with_config(db_path: PathBuf, config: DbConfig) -> Result<Self> {
        let size = config.pool_size.clamp(1, MAX_POOL_SIZE);
        let fresh_database = !db_path.is_file()
            || std::fs::metadata(&db_path)
                .map(|metadata| metadata.len() == 0)
                .unwrap_or(true);
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let (conn, dirty_flags) = open_db_tracked(&db_path, config.read_only)?;
            conns.push(PoolEntry { conn, dirty_flags });
        }
        // Writable primary process must ensure schema exists (fail closed).
        if !config.read_only {
            ensure_writable_startup_schema(&conns[0].conn, fresh_database)?;
            // Statistics have to be collected before the first slow query runs,
            // and refreshed as the library grows. This also covers a fresh
            // install: an empty database analyzes in 0.17ms, and without this
            // the database would grow to full size before its first restart and
            // serve the mis-planned tag search in the meantime. A failure must
            // not block startup: the data stays correct, just slowly queried.
            if let Err(error) = ensure_query_planner_stats(&conns[0].conn) {
                log_error!("query planner statistics bootstrap failed: {error}");
            }
            conns[0].dirty_flags.store(0, Ordering::Release);
        } else {
            // Read-only: require at least artists table so empty files fail early.
            require_core_schema(&conns[0].conn)?;
        }
        Ok(Self {
            db_path,
            config: DbConfig {
                read_only: config.read_only,
                pool_size: size,
            },
            conns: Mutex::new(PoolState {
                idle: conns,
                live: size,
            }),
            available: Condvar::new(),
        })
    }

    /// Open a pool against an already-initialized database without re-running
    /// startup schema DDL migrations or `ANALYZE`. Fails closed if the core
    /// schema is absent.
    pub fn open_existing(db_path: PathBuf, config: DbConfig) -> Result<Self> {
        let size = config.pool_size.clamp(1, MAX_POOL_SIZE);
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let (conn, dirty_flags) = open_db_tracked(&db_path, config.read_only)?;
            conns.push(PoolEntry { conn, dirty_flags });
        }
        require_core_schema(&conns[0].conn)?;
        Ok(Self {
            db_path,
            config: DbConfig {
                read_only: config.read_only,
                pool_size: size,
            },
            conns: Mutex::new(PoolState {
                idle: conns,
                live: size,
            }),
            available: Condvar::new(),
        })
    }

    pub fn config(&self) -> DbConfig {
        self.config
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn get(self: &Arc<Self>) -> Result<PooledConn> {
        let deadline = Instant::now() + pool_acquire_timeout();
        let mut state = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(entry) = state.idle.pop() {
                entry.dirty_flags.store(0, Ordering::Release);
                return Ok(PooledConn {
                    pool: Arc::clone(self),
                    conn: Some(entry.conn),
                    dirty_flags: entry.dirty_flags,
                });
            }
            // Pool fully checked out: wait for a return instead of opening an
            // unbounded extra connection (each writable open re-runs WAL
            // PRAGMAs and competes with the scanner for locks).
            if state.live >= self.config.pool_size {
                let now = Instant::now();
                if now >= deadline {
                    anyhow::bail!(
                        "database connection pool busy: {} live connections",
                        state.live
                    );
                }
                let (next, wait) = self
                    .available
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                if wait.timed_out() && state.idle.is_empty() {
                    anyhow::bail!(
                        "database connection pool busy: {} live connections",
                        state.live
                    );
                }
                continue;
            }
            // Reserve the slot before dropping the pool mutex so opening the
            // SQLite handle and running PRAGMAs never blocks other borrowers.
            state.live += 1;
            drop(state);
            match open_db_tracked(&self.db_path, self.config.read_only) {
                Ok((conn, dirty_flags)) => {
                    return Ok(PooledConn {
                        pool: Arc::clone(self),
                        conn: Some(conn),
                        dirty_flags,
                    });
                }
                Err(error) => {
                    let mut guard = self.conns.lock().unwrap_or_else(|e| e.into_inner());
                    guard.live = guard.live.saturating_sub(1);
                    self.available.notify_one();
                    return Err(error);
                }
            }
        }
    }
}
impl std::ops::Deref for PooledConn {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        // Invariant: `conn` is only taken by `Drop`, so it is always `Some`
        // while a pooled connection is borrowable. If this ever fires, the
        // pool was borrowed after drop; a loud panic beats handing back a
        // missing connection.
        self.conn.as_ref().expect("pooled connection missing")
    }
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let dirty = self.dirty_flags.swap(0, Ordering::AcqRel);
            // A connection returned mid-transaction would leak its locks and
            // uncommitted state into the next borrower (a failed COMMIT on a
            // call site leaves the transaction open). Roll any open
            // transaction back before re-pooling; if even the rollback fails,
            // discard the connection entirely.
            if !conn.is_autocommit() && conn.execute_batch("ROLLBACK").is_err() {
                if dirty != 0 {
                    bump_db_write_generation();
                }
                if let Ok(mut state) = self.pool.conns.lock() {
                    state.live = state.live.saturating_sub(1);
                }
                self.pool.available.notify_one();
                return;
            }
            if dirty != 0 {
                bump_db_write_generation();
            }
            if let Ok(mut state) = self.pool.conns.lock() {
                // Do not grow the idle list beyond configured size; a surplus
                // connection is closed instead (and stops counting as live).
                if state.idle.len() < self.pool.config.pool_size {
                    state.idle.push(PoolEntry {
                        conn,
                        dirty_flags: Arc::clone(&self.dirty_flags),
                    });
                } else {
                    state.live = state.live.saturating_sub(1);
                }
            }
            self.pool.available.notify_one();
        }
    }
}

fn open_db_tracked(path: &Path, read_only: bool) -> Result<(Connection, Arc<AtomicU8>)> {
    if read_only {
        Ok((open_readonly_db(path)?, Arc::new(AtomicU8::new(0))))
    } else {
        open_writable_db_tracked(path)
    }
}

fn open_readonly_db(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = if env_bool("GALLERY_ACCEL_SQLITE_IMMUTABLE", false) {
        let uri = sqlite_immutable_uri(path);
        Connection::open_with_flags(&uri, flags)
            .with_context(|| format!("open immutable sqlite database {}", path.display()))?
    } else {
        Connection::open_with_flags(path, flags)
            .with_context(|| format!("open read-only sqlite database {}", path.display()))?
    };
    configure_connection(&conn, true)?;
    Ok(conn)
}

fn open_writable_db_tracked(path: &Path) -> Result<(Connection, Arc<AtomicU8>)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create data dir {}", parent.display()))?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("open read-write sqlite database {}", path.display()))?;
    configure_connection(&conn, false)?;
    let dirty_flags = Arc::new(AtomicU8::new(0));
    install_catalog_write_hooks(&conn, &dirty_flags);
    Ok((conn, dirty_flags))
}

pub fn open_writable_db(path: &Path) -> Result<Connection> {
    open_writable_db_tracked(path).map(|(conn, _)| conn)
}

fn install_catalog_write_hooks(conn: &Connection, dirty_flags: &Arc<AtomicU8>) {
    let update_flags = Arc::clone(dirty_flags);
    conn.update_hook(Some(
        move |_action: rusqlite::hooks::Action, db: &str, table: &str, _rowid: i64| {
            if db == "main" && is_item_count_table(table) && !item_count_invalidation_suppressed() {
                let prev = update_flags.load(Ordering::Relaxed);
                if (prev & DIRTY_TX) == 0 {
                    update_flags.store(prev | DIRTY_TX | DIRTY_CONN, Ordering::Release);
                    bump_db_write_generation();
                }
            }
        },
    ));
    let commit_flags = Arc::clone(dirty_flags);
    conn.commit_hook(Some(move || {
        let prev = commit_flags.load(Ordering::Acquire);
        if (prev & DIRTY_TX) != 0 {
            commit_flags.store(prev & !DIRTY_TX, Ordering::Release);
            bump_db_write_generation();
        }
        false
    }));
    let rollback_flags = Arc::clone(dirty_flags);
    conn.rollback_hook(Some(move || {
        let prev = rollback_flags.load(Ordering::Acquire);
        if (prev & DIRTY_TX) != 0 {
            rollback_flags.store(prev & !DIRTY_TX, Ordering::Release);
        }
    }));
}

fn require_core_schema(conn: &Connection) -> Result<()> {
    let has_artists: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM sqlite_master WHERE type='table' AND name='artists'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_artists == 0 {
        return Err(anyhow!(
            "database has no schema (missing artists); refuse empty sqlite file"
        ));
    }
    Ok(())
}

/// Minimal product schema for pure-Rust first boot (mirrors Python init_db core).
fn ensure_product_schema(conn: &Connection, _create_indexes: bool) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS artists (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            path TEXT UNIQUE NOT NULL,
            missing INTEGER NOT NULL DEFAULT 0,
            missing_at REAL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            file_path TEXT UNIQUE NOT NULL,
            file_name TEXT NOT NULL,
            file_size INTEGER NOT NULL DEFAULT 0,
            file_mtime REAL NOT NULL DEFAULT 0,
            folder_name TEXT NOT NULL DEFAULT '',
            date TEXT NOT NULL DEFAULT '',
            detected_date TEXT NOT NULL DEFAULT '',
            manual_date TEXT DEFAULT NULL,
            auto_role TEXT NOT NULL DEFAULT '',
            manual_role TEXT DEFAULT NULL,
            tags TEXT NOT NULL DEFAULT '[]',
            is_archive INTEGER NOT NULL DEFAULT 0,
            media_type TEXT NOT NULL DEFAULT 'image',
            content_hash TEXT NOT NULL DEFAULT '',
            hash_status TEXT NOT NULL DEFAULT 'pending',
            hash_updated_at REAL,
            st_dev INTEGER,
            st_ino INTEGER,
            missing INTEGER NOT NULL DEFAULT 0,
            missing_at REAL,
            scanned_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            width INTEGER NOT NULL DEFAULT 0,
            height INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tags (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0,
            UNIQUE(artist_id, name)
        );
        CREATE TABLE IF NOT EXISTS item_tags (
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            PRIMARY KEY(item_id, tag_id)
        );
        CREATE TABLE IF NOT EXISTS item_favorites (
            item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS recycle_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            original_item_id INTEGER NOT NULL,
            artist_id INTEGER NOT NULL,
            original_path TEXT NOT NULL,
            recycled_path TEXT NOT NULL,
            item_snapshot TEXT NOT NULL,
            tag_ids_snapshot TEXT NOT NULL DEFAULT '[]',
            tag_single_refs_snapshot TEXT NOT NULL DEFAULT '[]',
            non_tag_single_ref_ids TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'recycled',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            restored_at REAL,
            restore_path TEXT NOT NULL DEFAULT '',
            last_error TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_recycle_entries_status_created
            ON recycle_entries(status, created_at DESC, id DESC);
        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS folder_rename_plans (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            source_folder TEXT NOT NULL,
            original_folder_name TEXT NOT NULL DEFAULT '',
            original_title TEXT NOT NULL DEFAULT '',
            parsed_date TEXT NOT NULL DEFAULT '',
            selected_tag_ids TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'needs_tags',
            file_count INTEGER NOT NULL DEFAULT 0,
            total_size INTEGER NOT NULL DEFAULT 0,
            max_mtime REAL NOT NULL DEFAULT 0,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            confirmed_at REAL,
            confirmation_source TEXT NOT NULL DEFAULT '',
            target_folder TEXT NOT NULL DEFAULT '',
            executed_at REAL,
            execution_log TEXT NOT NULL DEFAULT '[]',
            format_snapshot TEXT NOT NULL DEFAULT '{}',
            plan_kind TEXT NOT NULL DEFAULT 'rename_folder',
            split_actions TEXT NOT NULL DEFAULT '[]',
            UNIQUE(artist_id, source_folder)
        );
        CREATE TABLE IF NOT EXISTS characters (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            series TEXT,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS character_references (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            character_id INTEGER NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
            embedding BLOB NOT NULL,
            embedding_dim INTEGER NOT NULL,
            embedding_model_repo_id TEXT NOT NULL DEFAULT '',
            embedding_model_variant TEXT NOT NULL DEFAULT '',
            embedding_model_file TEXT NOT NULL DEFAULT '',
            embedding_updated_at REAL,
            source_type TEXT NOT NULL DEFAULT 'gallery_item',
            item_id INTEGER REFERENCES items(id) ON DELETE SET NULL,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS character_recognition_results (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER NOT NULL UNIQUE,
            character_id INTEGER,
            status TEXT NOT NULL,
            top_score REAL,
            second_score REAL,
            gap REAL,
            threshold REAL,
            reference_count INTEGER NOT NULL DEFAULT 0,
            checked_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            error TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS ccip_item_embeddings (
            content_hash TEXT NOT NULL,
            model_key TEXT NOT NULL,
            embedding BLOB NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            PRIMARY KEY (content_hash, model_key)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS scan_seen (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scan_id TEXT NOT NULL,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            file_path TEXT NOT NULL,
            media_type TEXT NOT NULL DEFAULT 'image',
            file_size INTEGER NOT NULL DEFAULT 0,
            file_mtime REAL NOT NULL DEFAULT 0,
            st_dev INTEGER,
            st_ino INTEGER,
            content_hash TEXT NOT NULL DEFAULT '',
            hash_status TEXT NOT NULL DEFAULT 'pending',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE INDEX IF NOT EXISTS idx_scan_seen_scan_artist
            ON scan_seen(scan_id, artist_id);
        CREATE INDEX IF NOT EXISTS idx_scan_seen_path
            ON scan_seen(scan_id, file_path);
        CREATE TABLE IF NOT EXISTS scan_candidates (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scan_id TEXT NOT NULL,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            file_path TEXT NOT NULL,
            file_name TEXT NOT NULL,
            file_size INTEGER NOT NULL DEFAULT 0,
            file_mtime REAL NOT NULL DEFAULT 0,
            folder_name TEXT NOT NULL DEFAULT '',
            date TEXT NOT NULL DEFAULT '',
            is_archive INTEGER NOT NULL DEFAULT 0,
            media_type TEXT NOT NULL DEFAULT 'image',
            content_hash TEXT NOT NULL DEFAULT '',
            hash_status TEXT NOT NULL DEFAULT 'pending',
            st_dev INTEGER,
            st_ino INTEGER,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            resolved_at REAL
        );
        CREATE TABLE IF NOT EXISTS move_candidates (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scan_candidate_id INTEGER REFERENCES scan_candidates(id) ON DELETE SET NULL,
            item_id INTEGER REFERENCES items(id) ON DELETE CASCADE,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            old_path TEXT NOT NULL,
            new_path TEXT NOT NULL,
            reason TEXT NOT NULL,
            content_hash TEXT NOT NULL DEFAULT '',
            st_dev INTEGER,
            st_ino INTEGER,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            resolved_at REAL
        );
        CREATE TABLE IF NOT EXISTS move_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
            old_path TEXT NOT NULL,
            new_path TEXT NOT NULL,
            reason TEXT NOT NULL,
            status TEXT NOT NULL,
            details TEXT NOT NULL DEFAULT '{}',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            applied_at REAL,
            reverted_at REAL
        );
        "#,
    )
    .context("initialize product schema")?;
    ensure_character_reference_columns(conn)?;
    ensure_characters_columns(conn)?;
    ensure_item_date_columns(conn)?;
    ensure_item_dimension_columns(conn)?;
    // Folder-archive schema (including its repair UPDATE) belongs to writable
    // startup so list endpoints never perform DDL/DML on read paths.
    crate::folder_archive::ensure_folder_schema(conn)?;
    // Housekeeping (every hash tick) asks "are there expired missing items
    // with no pending move candidate", which needs these two: the existing
    // items index leads with artist_id and the existing move_candidates
    // indexes lead with status or scan_candidate_id, so the probe and its
    // NOT EXISTS subquery both fell back to a full scan of items plus one
    // lookups per row. They must be created on every writable startup, not
    // only fresh databases: a library migrated from the legacy backend (or
    // from an older package) never takes the fresh-database path again, and
    // without this batch its probe degrades to a per-tick full items scan.
    // Both are partial/narrow indexes, so the one-time build on a migrated
    // library stays cheap.
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_items_missing_at
            ON items(missing, missing_at) WHERE missing_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_move_candidates_item_status
            ON move_candidates(item_id, status);
        CREATE INDEX IF NOT EXISTS idx_items_content_hash_global
            ON items(content_hash, missing, artist_id, id)
            WHERE hash_status='done' AND content_hash != '';
        CREATE INDEX IF NOT EXISTS idx_items_active_date
            ON items(date DESC, id DESC)
            WHERE missing = 0;
        CREATE INDEX IF NOT EXISTS idx_items_artist_active_date
            ON items(artist_id, date DESC, id DESC)
            WHERE missing = 0;
        DROP INDEX IF EXISTS idx_items_artist_active_media;
        CREATE INDEX IF NOT EXISTS idx_items_artist_active_media_date
            ON items(artist_id, media_type, is_archive, date DESC, id DESC)
            WHERE missing = 0;
        CREATE INDEX IF NOT EXISTS idx_items_artist_active_path
            ON items(artist_id, file_path, media_type, is_archive)
            WHERE missing = 0;
        CREATE INDEX IF NOT EXISTS idx_items_active_media_date
            ON items(media_type, is_archive, date DESC, id DESC)
            WHERE missing = 0;
        DROP INDEX IF EXISTS idx_items_active_archive_date;
        CREATE INDEX IF NOT EXISTS idx_items_archive_active_date
            ON items(date DESC, id DESC)
            WHERE missing = 0 AND (media_type = 'archive' OR is_archive = 1);
        CREATE INDEX IF NOT EXISTS idx_items_artist_archive_active
            ON items(artist_id, missing, date DESC, id DESC, file_path, file_name, file_size, file_mtime, media_type, is_archive)
            WHERE missing = 0 AND (media_type = 'archive' OR is_archive = 1);
        CREATE INDEX IF NOT EXISTS idx_items_active_scanned
            ON items(scanned_at DESC, id DESC)
            WHERE missing = 0;
        CREATE INDEX IF NOT EXISTS idx_items_active_size
            ON items(file_size DESC, id DESC)
            WHERE missing = 0;
        CREATE INDEX IF NOT EXISTS idx_items_missing_size
            ON items(file_size, artist_id)
            WHERE missing = 1;
        CREATE INDEX IF NOT EXISTS idx_items_active_undated
            ON items(date DESC, id DESC, artist_id, media_type, is_archive)
            WHERE missing = 0
              AND COALESCE(manual_date, '') = ''
              AND COALESCE(detected_date, '') = ''
              AND (COALESCE(date, '') = '' OR substr(date, 1, 4) = '0000');
        CREATE INDEX IF NOT EXISTS idx_items_missing_dimensions
            ON items(id)
            WHERE missing = 0 AND media_type IN ('image', 'video') AND (width <= 0 OR height <= 0);
        CREATE INDEX IF NOT EXISTS idx_tags_name
            ON tags(name, artist_id);
        CREATE INDEX IF NOT EXISTS idx_folder_rename_plans_active_log
            ON folder_rename_plans(id DESC)
            WHERE execution_log != '[]' OR status = 'manual_review';
        DROP INDEX IF EXISTS idx_folder_rename_plans_history;
        CREATE INDEX IF NOT EXISTS idx_folder_rename_plans_history_v2
            ON folder_rename_plans(
                MAX(COALESCE(executed_at, 0.0), COALESCE(updated_at, 0.0), COALESCE(created_at, 0.0)) DESC,
                id DESC
            )
            WHERE executed_at IS NOT NULL OR execution_log != '[]';
        CREATE INDEX IF NOT EXISTS idx_move_history_recent
            ON move_history(COALESCE(reverted_at, applied_at, created_at) DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_move_history_created
            ON move_history(created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_move_history_status_created
            ON move_history(status, created_at DESC, id DESC);
        DROP INDEX IF EXISTS idx_items_path;
        DROP INDEX IF EXISTS idx_items_role;
        DROP INDEX IF EXISTS idx_items_auto_role;
        DROP INDEX IF EXISTS idx_item_tags_item;
        DROP INDEX IF EXISTS idx_tags_artist;
        DROP INDEX IF EXISTS idx_items_artist;
        DROP INDEX IF EXISTS idx_items_date;
        DROP INDEX IF EXISTS idx_items_media;
        CREATE INDEX IF NOT EXISTS idx_items_st_dev_ino
            ON items(st_dev, st_ino, artist_id)
            WHERE st_dev IS NOT NULL AND st_ino IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_items_archive ON items(artist_id, is_archive);
        CREATE INDEX IF NOT EXISTS idx_items_missing ON items(artist_id, missing);
        CREATE INDEX IF NOT EXISTS idx_items_hash_missing
            ON items(artist_id, content_hash, missing);
        CREATE INDEX IF NOT EXISTS idx_items_inode_missing
            ON items(artist_id, st_dev, st_ino, missing);
        CREATE INDEX IF NOT EXISTS idx_characters_name_nocase
            ON characters(name COLLATE NOCASE);
        CREATE INDEX IF NOT EXISTS idx_character_references_character
            ON character_references(character_id);
        CREATE INDEX IF NOT EXISTS idx_character_references_item
            ON character_references(item_id);
        CREATE INDEX IF NOT EXISTS idx_character_references_source
            ON character_references(source_type);
        CREATE INDEX IF NOT EXISTS idx_character_references_sig
            ON character_references(verified, item_id, id);
        CREATE INDEX IF NOT EXISTS idx_character_references_model
            ON character_references(
                embedding_model_repo_id,
                embedding_model_variant,
                embedding_model_file,
                embedding_dim
            );
        CREATE INDEX IF NOT EXISTS idx_ccip_item_embeddings_key
            ON ccip_item_embeddings(model_key, content_hash);
        CREATE INDEX IF NOT EXISTS idx_scan_seen_hash
            ON scan_seen(scan_id, artist_id, content_hash);
        CREATE INDEX IF NOT EXISTS idx_scan_candidates_status
            ON scan_candidates(status, artist_id);
        CREATE INDEX IF NOT EXISTS idx_scan_candidates_scan_status
            ON scan_candidates(scan_id, status);
        CREATE INDEX IF NOT EXISTS idx_scan_candidates_path
            ON scan_candidates(file_path);
        CREATE INDEX IF NOT EXISTS idx_scan_candidates_hash
            ON scan_candidates(artist_id, content_hash, status);
        CREATE INDEX IF NOT EXISTS idx_scan_candidates_hash_queue
            ON scan_candidates(status, hash_status, id);
        CREATE INDEX IF NOT EXISTS idx_move_candidates_status
            ON move_candidates(status, artist_id);
        CREATE INDEX IF NOT EXISTS idx_move_candidates_status_created
            ON move_candidates(status, created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_move_candidates_scan_candidate_status
            ON move_candidates(scan_candidate_id, status);
        CREATE INDEX IF NOT EXISTS idx_move_candidates_new_path
            ON move_candidates(new_path);
        CREATE INDEX IF NOT EXISTS idx_move_candidates_new_path_status
            ON move_candidates(new_path, status);
        CREATE INDEX IF NOT EXISTS idx_move_history_item ON move_history(item_id);
        CREATE INDEX IF NOT EXISTS idx_move_history_status ON move_history(status);
        CREATE INDEX IF NOT EXISTS idx_folder_rename_artist_status
            ON folder_rename_plans(artist_id, status);
        "#,
    )?;
    if table_has_column(conn, "artists", "missing")? {
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_artists_missing ON artists(missing)",
            [],
        )?;
    }
    ensure_covering_item_tags_tag_index(conn)?;
    ensure_partial_hash_queue_index(conn)?;
    ensure_query_acceleration_schema(conn)?;
    cleanup_legacy_missing_archive_plans(conn)?;
    require_core_schema(conn)?;
    Ok(())
}

fn ensure_covering_item_tags_tag_index(conn: &Connection) -> Result<()> {
    let existing_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_item_tags_tag'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let already_covering = existing_sql
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_lowercase().contains("item_id"));
    if already_covering {
        return Ok(());
    }
    if existing_sql.is_some() {
        conn.execute("DROP INDEX IF EXISTS idx_item_tags_tag", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags(tag_id, item_id)",
        [],
    )?;
    Ok(())
}

/// Unique 3-character Private Use Area trigram encoding an `artist_id`
/// (`0..16_777_216`) inside `items_search_fts`, enabling native C-level
/// inverted-list intersection for artist-scoped FTS5 searches.
pub(crate) fn fts_artist_token(artist_id: i64) -> Option<String> {
    if !(0..16_777_216).contains(&artist_id) {
        return None;
    }
    let id = artist_id as u32;
    let c0 = char::from_u32(0xE000 + ((id / 65_536) % 256))?;
    let c1 = char::from_u32(0xE000 + ((id / 256) % 256))?;
    let c2 = char::from_u32(0xE000 + (id % 256))?;
    let mut out = String::with_capacity(9);
    out.push(c0);
    out.push(c1);
    out.push(c2);
    Some(out)
}

/// True when `err` is strictly SQLite's `no such table` error for `table`,
/// allowing read paths to fall back cleanly on minimal unit-test fixtures or
/// un-upgraded read-only databases without masking real SQLite errors.
pub(crate) fn is_missing_aux_table_error(err: &rusqlite::Error, table: &str) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(msg)) => {
            let lower = msg.to_ascii_lowercase();
            let target = table.to_ascii_lowercase();
            lower.contains("no such table")
                && (lower.ends_with(&format!(": {target}"))
                    || lower.ends_with(&format!(".{target}")))
        }
        _ => false,
    }
}

/// Checks whether an optional query-acceleration table exists in `sqlite_master`.
pub(crate) fn aux_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    table_exists(conn, table)
}

const QUERY_ACCEL_SCHEMA_MARKER: &str = "query_accel_schema_v1";

const QUERY_ACCEL_OBJECTS: &[&str] = &[
    "artist_item_counts",
    "tag_item_counts",
    "artist_folder_counts",
    "date_item_counts",
    "artist_month_item_counts",
    "items_search_fts",
    "items_search_fts_vocab",
];

fn query_accel_schema_ready(conn: &Connection) -> Result<bool> {
    if get_app_setting(conn, QUERY_ACCEL_SCHEMA_MARKER)?.as_deref() != Some("1") {
        return Ok(false);
    }
    for name in QUERY_ACCEL_OBJECTS {
        if !table_exists(conn, name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

const QUERY_ACCEL_TRIGGERS: &[&str] = &[
    "trg_qaccel_artist_counts_items_ai",
    "trg_qaccel_artist_counts_items_bd",
    "trg_qaccel_artist_counts_items_bu",
    "trg_qaccel_artist_counts_items_au",
    "trg_qaccel_artist_counts_tags_bi",
    "trg_qaccel_artist_counts_tags_ad",
    "trg_qaccel_artist_counts_favs_bi",
    "trg_qaccel_artist_counts_favs_ad",
    "trg_qaccel_artists_ad",
    "trg_qaccel_tag_counts_it_bi",
    "trg_qaccel_tag_counts_it_ad",
    "trg_qaccel_tag_counts_items_bd",
    "trg_qaccel_tag_counts_items_bu",
    "trg_qaccel_tag_counts_items_au",
    "trg_qaccel_tag_counts_tags_ad",
    "trg_qaccel_folders_items_ai",
    "trg_qaccel_folders_items_bd",
    "trg_qaccel_folders_items_bu",
    "trg_qaccel_folders_items_au",
    "trg_qaccel_dates_items_ai",
    "trg_qaccel_dates_items_bd",
    "trg_qaccel_dates_items_bu",
    "trg_qaccel_dates_items_au",
    "trg_qaccel_fts_items_ai",
    "trg_qaccel_fts_items_bd",
    "trg_qaccel_fts_items_bu",
    "trg_qaccel_fts_items_au",
];

const QUERY_ACCEL_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS artist_item_counts (
    artist_id INTEGER PRIMARY KEY,
    visible_count INTEGER NOT NULL DEFAULT 0,
    image_count INTEGER NOT NULL DEFAULT 0,
    video_count INTEGER NOT NULL DEFAULT 0,
    source_count INTEGER NOT NULL DEFAULT 0,
    text_count INTEGER NOT NULL DEFAULT 0,
    archive_count INTEGER NOT NULL DEFAULT 0,
    image_only_count INTEGER NOT NULL DEFAULT 0,
    undated_count INTEGER NOT NULL DEFAULT 0,
    tagged_count INTEGER NOT NULL DEFAULT 0,
    organized_count INTEGER NOT NULL DEFAULT 0,
    favorite_count INTEGER NOT NULL DEFAULT 0,
    visible_favorite_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
DELETE FROM artist_item_counts;

CREATE TABLE IF NOT EXISTS tag_item_counts (
    tag_id INTEGER PRIMARY KEY,
    visible_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
DELETE FROM tag_item_counts;

CREATE TABLE IF NOT EXISTS artist_folder_counts (
    artist_id INTEGER NOT NULL,
    dir_path TEXT NOT NULL,
    item_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (artist_id, dir_path)
) WITHOUT ROWID;
DELETE FROM artist_folder_counts;

CREATE TABLE IF NOT EXISTS date_item_counts (
    date TEXT PRIMARY KEY,
    visible_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
DELETE FROM date_item_counts;

CREATE TABLE IF NOT EXISTS artist_month_item_counts (
    artist_id INTEGER NOT NULL,
    ym TEXT NOT NULL,
    visible_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (artist_id, ym)
) WITHOUT ROWID;
DELETE FROM artist_month_item_counts;

DROP TABLE IF EXISTS items_search_fts_vocab;
DROP TABLE IF EXISTS items_search_fts;
CREATE VIRTUAL TABLE items_search_fts USING fts5(
    search_text,
    content='',
    contentless_delete=1,
    detail=full,
    tokenize='trigram case_sensitive 1'
);
CREATE VIRTUAL TABLE items_search_fts_vocab USING fts5vocab(items_search_fts, row);
"#;

const ARTIST_COUNT_COLS: &[&str] = &[
    "visible_count",
    "image_count",
    "video_count",
    "source_count",
    "text_count",
    "archive_count",
    "image_only_count",
    "undated_count",
    "tagged_count",
    "organized_count",
    "favorite_count",
    "visible_favorite_count",
];

fn qaccel_vis(p: &str) -> String {
    format!(
        "({p}media_type IN ('image', 'video', 'source', 'archive', 'text') OR {p}is_archive = 1)"
    )
}

fn qaccel_undated(p: &str) -> String {
    format!(
        "(COALESCE({p}manual_date, '') = '' AND COALESCE({p}detected_date, '') = '' AND (COALESCE({p}date, '') = '' OR substr({p}date, 1, 4) = '0000'))"
    )
}

fn qaccel_artist_count_cases(p: &str) -> Vec<String> {
    let vis = qaccel_vis(p);
    let und = qaccel_undated(p);
    let has_tag = format!("EXISTS (SELECT 1 FROM item_tags WHERE item_id = {p}id)");
    let has_fav = format!("EXISTS (SELECT 1 FROM item_favorites WHERE item_id = {p}id)");
    vec![
        format!("CASE WHEN {vis} THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}media_type = 'image' AND {p}is_archive = 0 THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}media_type = 'video' AND {p}is_archive = 0 THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}media_type = 'source' AND {p}is_archive = 0 THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}media_type = 'text' AND {p}is_archive = 0 THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}is_archive = 1 OR {p}media_type = 'archive' THEN 1 ELSE 0 END"),
        format!("CASE WHEN {p}media_type IN ('image', 'video', 'source') THEN 1 ELSE 0 END"),
        format!("CASE WHEN {vis} AND {und} THEN 1 ELSE 0 END"),
        format!("CASE WHEN {vis} AND {has_tag} THEN 1 ELSE 0 END"),
        format!(
            "CASE WHEN {vis} AND {has_tag} AND NOT {und} AND COALESCE({p}folder_name, '') != '' THEN 1 ELSE 0 END"
        ),
        format!("CASE WHEN {has_fav} THEN 1 ELSE 0 END"),
        format!("CASE WHEN {vis} AND {has_fav} THEN 1 ELSE 0 END"),
    ]
}

fn qaccel_dir_path(p: &str) -> String {
    let fp = format!("replace(COALESCE({p}file_path, ''), '\\', '/')");
    let fn_ = format!("COALESCE({p}file_name, '')");
    format!(
        "CASE WHEN length({fn_}) > 0 AND instr({fn_}, '/') = 0 AND instr({fn_}, '\\') = 0 \
         AND length({fp}) > length({fn_}) \
         AND substr({fp}, length({fp}) - length({fn_})) = '/' || {fn_} \
         THEN rtrim(substr({fp}, 1, length({fp}) - length({fn_}) - 1), '/') \
         ELSE char(1) || COALESCE({p}file_path, '') END"
    )
}

fn qaccel_fts_text(p: &str) -> String {
    format!(
        "lower(char(57344 + ((MAX({p}artist_id, 0) / 65536) % 256)) \
         || char(57344 + ((MAX({p}artist_id, 0) / 256) % 256)) \
         || char(57344 + (MAX({p}artist_id, 0) % 256)) \
         || char(31) || COALESCE({p}file_path, '') \
         || CASE WHEN length(COALESCE({p}file_name, '')) > 0 AND instr(COALESCE({p}file_path, ''), {p}file_name) = 0 THEN char(31) || {p}file_name ELSE '' END \
         || CASE WHEN length(COALESCE({p}folder_name, '')) > 0 AND instr(COALESCE({p}file_path, ''), {p}folder_name) = 0 THEN char(31) || {p}folder_name ELSE '' END \
         || char(31))"
    )
}

fn build_query_accel_drop_triggers_sql() -> String {
    QUERY_ACCEL_TRIGGERS
        .iter()
        .map(|name| format!("DROP TRIGGER IF EXISTS {name};"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_query_accel_backfill_sql() -> String {
    let cols = ARTIST_COUNT_COLS.join(", ");
    let sums = qaccel_artist_count_cases("i.")
        .into_iter()
        .map(|expr| format!("SUM({expr})"))
        .collect::<Vec<_>>()
        .join(", ");
    let vis_i = qaccel_vis("i.");
    let vis = qaccel_vis("");
    let dir_path = qaccel_dir_path("");
    let fts_text = qaccel_fts_text("");
    format!(
        "INSERT INTO artist_item_counts (artist_id, {cols})
         SELECT i.artist_id, {sums} FROM items i WHERE i.missing = 0 GROUP BY i.artist_id;
         INSERT INTO tag_item_counts (tag_id, visible_count)
         SELECT it.tag_id, COUNT(*) FROM item_tags it JOIN items i ON i.id = it.item_id
         WHERE i.missing = 0 AND {vis_i} GROUP BY it.tag_id;
         INSERT INTO artist_folder_counts (artist_id, dir_path, item_count)
         SELECT artist_id, {dir_path} AS dir_path, COUNT(*) FROM items
         WHERE missing = 0 AND {vis} GROUP BY artist_id, dir_path;
         INSERT INTO date_item_counts (date, visible_count)
         SELECT COALESCE(date, ''), COUNT(*) FROM items WHERE missing = 0 AND {vis} GROUP BY COALESCE(date, '');
         INSERT INTO artist_month_item_counts (artist_id, ym, visible_count)
         SELECT artist_id, substr(COALESCE(date, ''), 1, 7), COUNT(*) FROM items
         WHERE missing = 0 AND {vis} GROUP BY artist_id, substr(COALESCE(date, ''), 1, 7);
         INSERT INTO items_search_fts (rowid, search_text)
         SELECT id, {fts_text} FROM items WHERE missing = 0 AND {vis};"
    )
}

fn build_query_accel_triggers_sql() -> String {
    let cols = ARTIST_COUNT_COLS.join(", ");
    let upsert_vals = qaccel_artist_count_cases("NEW.").join(", ");
    let upsert_sets = ARTIST_COUNT_COLS
        .iter()
        .map(|c| format!("{c} = {c} + excluded.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let artist_add_body = format!(
        "INSERT INTO artist_item_counts (artist_id, {cols}) VALUES (NEW.artist_id, {upsert_vals})
         ON CONFLICT(artist_id) DO UPDATE SET {upsert_sets};"
    );
    let artist_sub_sets = ARTIST_COUNT_COLS
        .iter()
        .zip(qaccel_artist_count_cases("OLD."))
        .map(|(c, expr)| format!("{c} = {c} - ({expr})"))
        .collect::<Vec<_>>()
        .join(", ");
    let artist_sub_body =
        format!("UPDATE artist_item_counts SET {artist_sub_sets} WHERE artist_id = OLD.artist_id;");
    let artist_upd_cond = "OLD.artist_id != NEW.artist_id OR OLD.missing != NEW.missing \
        OR OLD.media_type != NEW.media_type OR OLD.is_archive != NEW.is_archive \
        OR COALESCE(OLD.manual_date, '') != COALESCE(NEW.manual_date, '') \
        OR COALESCE(OLD.detected_date, '') != COALESCE(NEW.detected_date, '') \
        OR COALESCE(OLD.date, '') != COALESCE(NEW.date, '') \
        OR COALESCE(OLD.folder_name, '') != COALESCE(NEW.folder_name, '')";

    let vis_i = qaccel_vis("i.");
    let vis_new = qaccel_vis("NEW.");
    let vis_old = qaccel_vis("OLD.");
    let und_i = qaccel_undated("i.");
    let dir_new = qaccel_dir_path("NEW.");
    let dir_old = qaccel_dir_path("OLD.");
    let fts_new = qaccel_fts_text("NEW.");

    let folder_upd_cond = "OLD.artist_id != NEW.artist_id \
        OR COALESCE(OLD.file_path, '') != COALESCE(NEW.file_path, '') \
        OR COALESCE(OLD.file_name, '') != COALESCE(NEW.file_name, '') \
        OR OLD.missing != NEW.missing OR OLD.media_type != NEW.media_type OR OLD.is_archive != NEW.is_archive";
    let folder_add_body = format!(
        "INSERT INTO artist_folder_counts (artist_id, dir_path, item_count) VALUES (NEW.artist_id, {dir_new}, 1)
         ON CONFLICT(artist_id, dir_path) DO UPDATE SET item_count = item_count + 1;"
    );
    let folder_sub_body = format!(
        "UPDATE artist_folder_counts SET item_count = item_count - 1 WHERE artist_id = OLD.artist_id AND dir_path = {dir_old};
         DELETE FROM artist_folder_counts WHERE artist_id = OLD.artist_id AND dir_path = {dir_old} AND item_count <= 0;"
    );

    let date_upd_cond = "OLD.artist_id != NEW.artist_id \
        OR COALESCE(OLD.date, '') != COALESCE(NEW.date, '') \
        OR OLD.missing != NEW.missing OR OLD.media_type != NEW.media_type OR OLD.is_archive != NEW.is_archive";
    let date_add_body =
        "INSERT INTO date_item_counts (date, visible_count) VALUES (COALESCE(NEW.date, ''), 1)
         ON CONFLICT(date) DO UPDATE SET visible_count = visible_count + 1;
         INSERT INTO artist_month_item_counts (artist_id, ym, visible_count)
         VALUES (NEW.artist_id, substr(COALESCE(NEW.date, ''), 1, 7), 1)
         ON CONFLICT(artist_id, ym) DO UPDATE SET visible_count = visible_count + 1;";
    let date_sub_body =
        "UPDATE date_item_counts SET visible_count = visible_count - 1 WHERE date = COALESCE(OLD.date, '');
         DELETE FROM date_item_counts WHERE date = COALESCE(OLD.date, '') AND visible_count <= 0;
         UPDATE artist_month_item_counts SET visible_count = visible_count - 1
         WHERE artist_id = OLD.artist_id AND ym = substr(COALESCE(OLD.date, ''), 1, 7);
         DELETE FROM artist_month_item_counts
         WHERE artist_id = OLD.artist_id AND ym = substr(COALESCE(OLD.date, ''), 1, 7) AND visible_count <= 0;";

    let fts_upd_cond = format!(
        "{folder_upd_cond} OR COALESCE(OLD.folder_name, '') != COALESCE(NEW.folder_name, '')"
    );
    let fts_add_body =
        format!("INSERT INTO items_search_fts (rowid, search_text) VALUES (NEW.id, {fts_new});");
    let tag_item_sub = "UPDATE tag_item_counts SET visible_count = visible_count - 1
        WHERE tag_id IN (SELECT tag_id FROM item_tags WHERE item_id = OLD.id);
        DELETE FROM tag_item_counts
        WHERE tag_id IN (SELECT tag_id FROM item_tags WHERE item_id = OLD.id) AND visible_count <= 0;";

    let artist_tag_delta = |sign: &str, row: &str| {
        format!(
            "UPDATE artist_item_counts SET tagged_count = tagged_count {sign} 1,
             organized_count = organized_count {sign} COALESCE((
                 SELECT CASE WHEN NOT {und_i} AND COALESCE(i.folder_name, '') != '' THEN 1 ELSE 0 END
                 FROM items i WHERE i.id = {row}.item_id
             ), 0)
             WHERE artist_id = (SELECT i.artist_id FROM items i WHERE i.id = {row}.item_id AND i.missing = 0 AND {vis_i});"
        )
    };
    let artist_fav_delta = |sign: &str, row: &str| {
        format!(
            "UPDATE artist_item_counts SET favorite_count = favorite_count {sign} 1,
             visible_favorite_count = visible_favorite_count {sign} COALESCE((
                 SELECT CASE WHEN {vis_i} THEN 1 ELSE 0 END FROM items i WHERE i.id = {row}.item_id
             ), 0)
             WHERE artist_id = (SELECT i.artist_id FROM items i WHERE i.id = {row}.item_id AND i.missing = 0);"
        )
    };

    format!(
        "CREATE TRIGGER trg_qaccel_artist_counts_items_ai AFTER INSERT ON items WHEN NEW.missing = 0 BEGIN {artist_add_body} END;
         CREATE TRIGGER trg_qaccel_artist_counts_items_bd BEFORE DELETE ON items WHEN OLD.missing = 0 BEGIN {artist_sub_body} END;
         CREATE TRIGGER trg_qaccel_artist_counts_items_bu BEFORE UPDATE OF artist_id, missing, media_type, is_archive, manual_date, detected_date, date, folder_name ON items WHEN OLD.missing = 0 AND ({artist_upd_cond}) BEGIN {artist_sub_body} END;
         CREATE TRIGGER trg_qaccel_artist_counts_items_au AFTER UPDATE OF artist_id, missing, media_type, is_archive, manual_date, detected_date, date, folder_name ON items WHEN NEW.missing = 0 AND ({artist_upd_cond}) BEGIN {artist_add_body} END;
         CREATE TRIGGER trg_qaccel_artist_counts_tags_bi BEFORE INSERT ON item_tags WHEN NOT EXISTS (SELECT 1 FROM item_tags WHERE item_id = NEW.item_id) BEGIN {} END;
         CREATE TRIGGER trg_qaccel_artist_counts_tags_ad AFTER DELETE ON item_tags WHEN NOT EXISTS (SELECT 1 FROM item_tags WHERE item_id = OLD.item_id) BEGIN {} END;
         CREATE TRIGGER trg_qaccel_artist_counts_favs_bi BEFORE INSERT ON item_favorites WHEN NOT EXISTS (SELECT 1 FROM item_favorites WHERE item_id = NEW.item_id) BEGIN {} END;
         CREATE TRIGGER trg_qaccel_artist_counts_favs_ad AFTER DELETE ON item_favorites BEGIN {} END;
         CREATE TRIGGER trg_qaccel_artists_ad AFTER DELETE ON artists BEGIN
             DELETE FROM artist_item_counts WHERE artist_id = OLD.id;
             DELETE FROM artist_folder_counts WHERE artist_id = OLD.id;
             DELETE FROM artist_month_item_counts WHERE artist_id = OLD.id;
         END;
         CREATE TRIGGER trg_qaccel_tag_counts_it_bi BEFORE INSERT ON item_tags WHEN NOT EXISTS (SELECT 1 FROM item_tags WHERE item_id = NEW.item_id AND tag_id = NEW.tag_id) BEGIN
             INSERT INTO tag_item_counts (tag_id, visible_count)
             SELECT NEW.tag_id, 1 FROM items i WHERE i.id = NEW.item_id AND i.missing = 0 AND {vis_i}
             ON CONFLICT(tag_id) DO UPDATE SET visible_count = visible_count + 1;
         END;
         CREATE TRIGGER trg_qaccel_tag_counts_it_ad AFTER DELETE ON item_tags BEGIN
             UPDATE tag_item_counts SET visible_count = visible_count - 1
             WHERE tag_id = OLD.tag_id AND EXISTS (SELECT 1 FROM items i WHERE i.id = OLD.item_id AND i.missing = 0 AND {vis_i});
             DELETE FROM tag_item_counts WHERE tag_id = OLD.tag_id AND visible_count <= 0;
         END;
         CREATE TRIGGER trg_qaccel_tag_counts_items_bd BEFORE DELETE ON items WHEN OLD.missing = 0 AND {vis_old} BEGIN {tag_item_sub} END;
         CREATE TRIGGER trg_qaccel_tag_counts_items_bu BEFORE UPDATE OF missing, media_type, is_archive ON items WHEN (OLD.missing = 0 AND {vis_old}) AND NOT (NEW.missing = 0 AND {vis_new}) BEGIN {tag_item_sub} END;
         CREATE TRIGGER trg_qaccel_tag_counts_items_au AFTER UPDATE OF missing, media_type, is_archive ON items WHEN NOT (OLD.missing = 0 AND {vis_old}) AND (NEW.missing = 0 AND {vis_new}) BEGIN
             INSERT INTO tag_item_counts (tag_id, visible_count) SELECT tag_id, 1 FROM item_tags WHERE item_id = NEW.id
             ON CONFLICT(tag_id) DO UPDATE SET visible_count = visible_count + 1;
         END;
         CREATE TRIGGER trg_qaccel_tag_counts_tags_ad AFTER DELETE ON tags BEGIN DELETE FROM tag_item_counts WHERE tag_id = OLD.id; END;
         CREATE TRIGGER trg_qaccel_folders_items_ai AFTER INSERT ON items WHEN NEW.missing = 0 AND {vis_new} BEGIN {folder_add_body} END;
         CREATE TRIGGER trg_qaccel_folders_items_bd BEFORE DELETE ON items WHEN OLD.missing = 0 AND {vis_old} BEGIN {folder_sub_body} END;
         CREATE TRIGGER trg_qaccel_folders_items_bu BEFORE UPDATE OF artist_id, file_path, file_name, missing, media_type, is_archive ON items WHEN OLD.missing = 0 AND {vis_old} AND ({folder_upd_cond}) BEGIN {folder_sub_body} END;
         CREATE TRIGGER trg_qaccel_folders_items_au AFTER UPDATE OF artist_id, file_path, file_name, missing, media_type, is_archive ON items WHEN NEW.missing = 0 AND {vis_new} AND ({folder_upd_cond}) BEGIN {folder_add_body} END;
         CREATE TRIGGER trg_qaccel_dates_items_ai AFTER INSERT ON items WHEN NEW.missing = 0 AND {vis_new} BEGIN {date_add_body} END;
         CREATE TRIGGER trg_qaccel_dates_items_bd BEFORE DELETE ON items WHEN OLD.missing = 0 AND {vis_old} BEGIN {date_sub_body} END;
         CREATE TRIGGER trg_qaccel_dates_items_bu BEFORE UPDATE OF artist_id, date, missing, media_type, is_archive ON items WHEN OLD.missing = 0 AND {vis_old} AND ({date_upd_cond}) BEGIN {date_sub_body} END;
         CREATE TRIGGER trg_qaccel_dates_items_au AFTER UPDATE OF artist_id, date, missing, media_type, is_archive ON items WHEN NEW.missing = 0 AND {vis_new} AND ({date_upd_cond}) BEGIN {date_add_body} END;
         CREATE TRIGGER trg_qaccel_fts_items_ai AFTER INSERT ON items WHEN NEW.missing = 0 AND {vis_new} BEGIN {fts_add_body} END;
         CREATE TRIGGER trg_qaccel_fts_items_bd BEFORE DELETE ON items WHEN OLD.missing = 0 AND {vis_old} BEGIN DELETE FROM items_search_fts WHERE rowid = OLD.id; END;
         CREATE TRIGGER trg_qaccel_fts_items_bu BEFORE UPDATE OF artist_id, file_path, file_name, folder_name, missing, media_type, is_archive ON items WHEN OLD.missing = 0 AND {vis_old} AND ({fts_upd_cond}) BEGIN DELETE FROM items_search_fts WHERE rowid = OLD.id; END;
         CREATE TRIGGER trg_qaccel_fts_items_au AFTER UPDATE OF artist_id, file_path, file_name, folder_name, missing, media_type, is_archive ON items WHEN NEW.missing = 0 AND {vis_new} AND ({fts_upd_cond}) BEGIN {fts_add_body} END;",
        artist_tag_delta("+", "NEW"),
        artist_tag_delta("-", "OLD"),
        artist_fav_delta("+", "NEW"),
        artist_fav_delta("-", "OLD"),
    )
}

fn ensure_query_acceleration_schema(conn: &Connection) -> Result<()> {
    if query_accel_schema_ready(conn)? {
        return Ok(());
    }
    let started = Instant::now();
    let has_items = query_opt(conn, "SELECT 1 FROM items LIMIT 1", [], |_| Ok(()))?.is_some();
    let tx = begin_immediate_tx(conn)?;
    tx.execute_batch(&build_query_accel_drop_triggers_sql())
        .context("drop stale query acceleration triggers")?;
    tx.execute_batch(QUERY_ACCEL_TABLES_SQL)
        .context("create query acceleration tables and FTS5 index")?;
    if has_items {
        tx.execute_batch(&build_query_accel_backfill_sql())
            .context("backfill query acceleration tables and FTS5 index")?;
    }
    tx.execute_batch(&build_query_accel_triggers_sql())
        .context("install query acceleration triggers")?;
    set_app_setting(&tx, QUERY_ACCEL_SCHEMA_MARKER, "1")
        .context("record query acceleration schema marker")?;
    tx.commit()?;
    if has_items {
        log_info!(
            "query acceleration schema and FTS5 trigram index initialized in {} ms",
            started.elapsed().as_millis()
        );
    }
    Ok(())
}

fn ensure_partial_hash_queue_index(conn: &Connection) -> Result<()> {
    let existing_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_items_hash_queue'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let already_partial = existing_sql.as_deref().is_some_and(|sql| {
        let lower = sql.to_ascii_lowercase();
        lower.contains("where") && lower.contains("hash_status = 'pending'")
    });
    if already_partial {
        return Ok(());
    }
    if existing_sql.is_some() {
        conn.execute("DROP INDEX IF EXISTS idx_items_hash_queue", [])?;
    }
    // Use an explicit disjunction of non-'done' statuses rather than
    // `hash_status != 'done'`: SQLite's partial-index implication prover
    // matches equality predicates against `OR` branches (`hash_status = 'pending'`,
    // `''`, `'error'`, `'processing'`), whereas `hash_status = 'pending'` does
    // not prove `hash_status != 'done'` and fell back to a full `SCAN items`.
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_items_hash_queue
         ON items(hash_status, id)
         WHERE missing = 0
           AND (hash_status = 'pending' OR hash_status = '' OR hash_status = 'error' OR hash_status = 'processing')",
        [],
    )?;
    Ok(())
}

pub fn ensure_query_planner_stats(conn: &Connection) -> Result<()> {
    refresh_query_planner_stats(conn).map(|_| ())
}

fn refresh_query_planner_stats(conn: &Connection) -> Result<bool> {
    let live_items: i64 = query_scalar(conn, "SELECT COUNT(*) FROM items", [])?;
    let live_item_tags: i64 = query_scalar(conn, "SELECT COUNT(*) FROM item_tags", [])?;
    if query_planner_stats_are_current(conn, live_items, live_item_tags)? {
        return Ok(false);
    }
    let started = Instant::now();
    let _ = conn.pragma_update(None, "analysis_limit", 1000i64);
    let analyze_res = conn
        .execute_batch("ANALYZE")
        .context("refresh query planner statistics failed");
    let _ = conn.pragma_update(None, "analysis_limit", 0i64);
    analyze_res?;
    for (key, value) in [
        (ANALYZED_ITEMS_SETTING, live_items),
        (ANALYZED_ITEM_TAGS_SETTING, live_item_tags),
        (
            ANALYZED_SCHEMA_VERSION_SETTING,
            CURRENT_STATS_SCHEMA_VERSION,
        ),
    ] {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at
             WHERE app_settings.value <> excluded.value",
            rusqlite::params![key, value.to_string()],
        )
        .context("record analyzed cardinality")?;
    }
    if live_items > 0 || live_item_tags > 0 {
        log_info!(
            "query planner statistics collected with ANALYZE in {} ms ({} items, {} item_tags)",
            started.elapsed().as_millis(),
            live_items,
            live_item_tags
        );
    }
    Ok(true)
}

fn query_planner_stats_are_current(
    conn: &Connection,
    live_items: i64,
    live_item_tags: i64,
) -> Result<bool> {
    let Some(analyzed_items) = recorded_setting_count(conn, ANALYZED_ITEMS_SETTING)? else {
        return Ok(false);
    };
    let Some(analyzed_item_tags) = recorded_setting_count(conn, ANALYZED_ITEM_TAGS_SETTING)? else {
        return Ok(false);
    };
    if recorded_setting_count(conn, ANALYZED_SCHEMA_VERSION_SETTING)?
        != Some(CURRENT_STATS_SCHEMA_VERSION)
    {
        return Ok(false);
    }
    Ok(cardinality_is_current(live_items, analyzed_items)
        && cardinality_is_current(live_item_tags, analyzed_item_tags))
}

fn cardinality_is_current(live: i64, analyzed: i64) -> bool {
    if analyzed == 0 {
        return live == 0;
    }
    live < analyzed.saturating_mul(STATS_REFRESH_FACTOR)
        && live.saturating_mul(STATS_REFRESH_FACTOR) > analyzed
}

const STATS_REFRESH_FACTOR: i64 = 4;
const DEFAULT_STATS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const ANALYZED_ITEMS_SETTING: &str = "query_planner_analyzed_items";
const ANALYZED_ITEM_TAGS_SETTING: &str = "query_planner_analyzed_item_tags";
const ANALYZED_SCHEMA_VERSION_SETTING: &str = "query_planner_stats_schema_version";
const CURRENT_STATS_SCHEMA_VERSION: i64 = 4;

#[derive(Debug)]
pub struct StatsRefreshGate {
    interval: Duration,
    last: Mutex<Option<Instant>>,
}

impl StatsRefreshGate {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Mutex::new(None),
        }
    }

    pub fn from_env() -> Self {
        Self::new(Duration::from_secs(env_parse(
            "GALLERY_STATS_REFRESH_INTERVAL",
            DEFAULT_STATS_REFRESH_INTERVAL.as_secs(),
        )))
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn maybe_refresh(&self, conn: &Connection) -> Result<bool> {
        if self.interval.is_zero() {
            return Ok(false);
        }
        {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if last.is_some_and(|prev| now.duration_since(prev) < self.interval) {
                return Ok(false);
            }
            *last = Some(now);
        }
        refresh_query_planner_stats(conn)?;
        Ok(true)
    }

    pub fn refresh_after_work(&self, conn: &Connection) {
        if let Err(error) = self.maybe_refresh(conn) {
            log_error!("query planner statistics refresh failed: {error:#}");
        }
    }
}

fn recorded_setting_count(conn: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(get_app_setting(conn, key)?.and_then(|v| v.trim().parse::<i64>().ok()))
}

fn ensure_character_reference_columns(conn: &Connection) -> Result<()> {
    ensure_columns(
        conn,
        "character_references",
        &[
            ("embedding_model_repo_id", "TEXT NOT NULL DEFAULT ''"),
            ("embedding_model_variant", "TEXT NOT NULL DEFAULT ''"),
            ("embedding_model_file", "TEXT NOT NULL DEFAULT ''"),
            ("embedding_updated_at", "REAL"),
            ("image_path", "TEXT"),
            ("prototype_role", "TEXT NOT NULL DEFAULT 'manual'"),
            ("verified", "INTEGER NOT NULL DEFAULT 1"),
        ],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_char_ref_verified
         ON character_references(verified, character_id)",
        [],
    )?;
    Ok(())
}

fn ensure_characters_columns(conn: &Connection) -> Result<()> {
    ensure_columns(conn, "characters", &[("series", "TEXT")])
}

fn ensure_item_date_columns(conn: &Connection) -> Result<()> {
    ensure_columns(
        conn,
        "items",
        &[
            ("detected_date", "TEXT NOT NULL DEFAULT ''"),
            ("manual_date", "TEXT"),
        ],
    )?;
    backfill_item_detected_dates(conn)
}

fn ensure_item_dimension_columns(conn: &Connection) -> Result<()> {
    ensure_columns(
        conn,
        "items",
        &[
            ("width", "INTEGER NOT NULL DEFAULT 0"),
            ("height", "INTEGER NOT NULL DEFAULT 0"),
        ],
    )
}

fn backfill_item_detected_dates(conn: &Connection) -> Result<()> {
    if get_app_setting(conn, "item_date_columns_v1")?.as_deref() == Some("1")
        || !table_has_column(conn, "artists", "path")?
    {
        return Ok(());
    }
    let rows = query_vec(
        conn,
        "SELECT i.id, a.path, i.file_path, i.date FROM items i
         JOIN artists a ON a.id=i.artist_id
         WHERE i.detected_date='' AND i.date != ''",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    let tx = begin_immediate_tx(conn)?;
    for (id, artist_path, file_path, legacy_date) in rows {
        let detected = backfill_detected_from_path(&artist_path, &file_path, &legacy_date);
        tx.execute(
            "UPDATE items SET detected_date=?1 WHERE id=?2",
            rusqlite::params![detected, id],
        )?;
    }
    set_app_setting(&tx, "item_date_columns_v1", "1")?;
    tx.commit()?;
    Ok(())
}

fn backfill_detected_from_path(artist_path: &str, file_path: &str, legacy_date: &str) -> String {
    let artist = artist_path.trim_end_matches('/');
    let full = file_path.trim_end_matches('/');
    if artist.is_empty() || full.is_empty() {
        return legacy_date.to_string();
    }
    let chain = if full == artist {
        ""
    } else if let Some(rest) = full.strip_prefix(&format!("{artist}/")) {
        rest
    } else {
        full
    };
    let date_folder = chain.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    match crate::media_type::extract_date_value_from_folder(date_folder) {
        Some(value) if value.canonical == legacy_date => value.raw,
        _ => legacy_date.to_string(),
    }
}

fn cleanup_legacy_missing_archive_plans(conn: &Connection) -> Result<()> {
    if get_app_setting(conn, "legacy_missing_archive_cleanup_v2")
        .context("read legacy_missing_archive_cleanup_v2 marker")?
        .as_deref()
        == Some("1")
    {
        return Ok(());
    }
    let candidates = query_vec(
        conn,
        "SELECT id, target_folder, execution_log FROM folder_rename_plans WHERE status='manual_review'",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    )?;
    let tx = begin_immediate_tx(conn)?;
    for (id, target, raw_log) in candidates {
        let name = target.rsplit('/').next().unwrap_or("");
        let bytes = name.as_bytes();
        let year_month = bytes.len() >= 8
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[..4].iter().all(u8::is_ascii_digit)
            && bytes[5..7].iter().all(u8::is_ascii_digit);
        let year_month_day =
            bytes.len() >= 11 && bytes[10] == b'-' && bytes[8..10].iter().all(u8::is_ascii_digit);
        let legacy_format = year_month && (year_month_day || bytes.get(8) != Some(&b' '));
        let source_missing = serde_json::from_str::<Value>(&raw_log)
            .ok()
            .and_then(|v| v.as_array().and_then(|rows| rows.last()).cloned())
            .and_then(|row| row.get("reason").and_then(Value::as_str).map(str::to_owned))
            .as_deref()
            == Some("source_missing");
        if legacy_format && source_missing {
            tx.execute("DELETE FROM folder_rename_plans WHERE id=?1", [id])?;
        }
    }
    set_app_setting(&tx, "legacy_missing_archive_cleanup_v2", "1")?;
    tx.commit()?;
    Ok(())
}

pub use crate::db_identity::normalize_configured_media_paths;

pub const DEFAULT_SQLITE_BUSY_TIMEOUT_MS: u64 = 30_000;

fn configure_connection(conn: &Connection, read_only: bool) -> Result<()> {
    let busy_timeout = env_parse("SQLITE_BUSY_TIMEOUT_MS", DEFAULT_SQLITE_BUSY_TIMEOUT_MS);
    let journal_size_limit = env_parse("SQLITE_JOURNAL_SIZE_LIMIT", 67_108_864i64);
    let mmap_size = env_parse("SQLITE_MMAP_SIZE", 33_554_432i64);
    let cache_size = env_parse("SQLITE_CACHE_SIZE", -16_000i64);

    conn.create_collation("NATURAL_NOCASE", |left: &str, right: &str| {
        natural_compare(left, right)
    })
    .context("register NATURAL_NOCASE collation")?;

    // Set busy_timeout before WAL/header PRAGMAs to avoid early SQLITE_BUSY.
    conn.pragma_update(None, "busy_timeout", busy_timeout as i64)?;
    if read_only {
        conn.pragma_update(None, "query_only", "ON")?;
    } else {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "journal_size_limit", journal_size_limit)?;
    }
    conn.pragma_update(None, "mmap_size", mmap_size)?;
    conn.pragma_update(None, "cache_size", cache_size)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.set_prepared_statement_cache_capacity(256);
    Ok(())
}

/// SQL identifiers interpolated into statement text must come from internal
/// constants only — never from user input. Fail loudly if that invariant is
/// ever violated instead of letting a future refactor become an injection.
pub(crate) fn sql_ident(name: &str) -> &str {
    let valid = !name.is_empty()
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    assert!(
        valid,
        "SQL identifier must be an internal constant: {name:?}"
    );
    name
}

fn sqlite_immutable_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b':' => {
                encoded.push(byte as char);
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    format!("file:{encoded}?mode=ro&immutable=1")
}

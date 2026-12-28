use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use chrono::{NaiveTime, Timelike};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{env_bool, env_parse, load_json_setting_opt, now_unix_secs, save_json_setting};
use crate::event_bus::EventBus;
use crate::hash_run::{
    env_hash_max_mbps, run_hash_batch_with_budget_and_mbps, IoPriorityIdleGuard, MAX_HASH_MBPS,
};
use crate::notifications::{
    spawn_background_notification, NotificationDispatcher, NotificationEventKind,
};
use crate::{
    create_db_backup, finish_pawchive_sync, get_pawchive_settings, pawchive_round_due,
    run_full_library_scan_claimed, run_pawchive_sync, try_begin_pawchive_sync, DbPool,
    HashCommitBudget, MediaRoots, ScanControl, StatsRefreshGate, SyncTrigger,
};

pub const KEY_WORKER_SCHEDULE: &str = "worker_schedule_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QuietHoursMode {
    /// Run heavy periodic tasks only inside the configured `quiet_hours` window.
    #[default]
    OnlyInWindow,
    /// Pause heavy periodic tasks during the configured `quiet_hours` window.
    PauseInWindow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerScheduleSettings {
    pub paused: bool,
    pub quiet_hours: Option<String>,
    pub quiet_hours_mode: QuietHoursMode,
    pub hash_max_mbps: u64,
}

impl Default for WorkerScheduleSettings {
    fn default() -> Self {
        Self {
            paused: false,
            quiet_hours: None,
            quiet_hours_mode: QuietHoursMode::OnlyInWindow,
            hash_max_mbps: 0,
        }
    }
}

/// Parse an `"HH:MM-HH:MM"` 24-hour range into `(start_minute, end_minute)` in `[0, 1440)`.
pub fn parse_quiet_hours(raw: &str) -> std::result::Result<(u16, u16), String> {
    let trimmed = raw.trim();
    let Some((start_str, end_str)) = trimmed.split_once('-') else {
        return Err("quiet_hours must use HH:MM-HH:MM format".to_string());
    };
    let start = parse_hhmm(start_str.trim())?;
    let end = parse_hhmm(end_str.trim())?;
    if start == end {
        return Err("quiet_hours start and end time must differ".to_string());
    }
    Ok((start, end))
}

fn parse_hhmm(raw: &str) -> std::result::Result<u16, String> {
    let Some((h_str, m_str)) = raw.split_once(':') else {
        return Err(format!("invalid time '{raw}'; expected HH:MM"));
    };
    if h_str.len() != 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid time '{raw}'; expected 2-digit HH:MM"));
    }
    let hour: u16 = h_str
        .parse()
        .map_err(|_| format!("invalid hour in '{raw}'"))?;
    let minute: u16 = m_str
        .parse()
        .map_err(|_| format!("invalid minute in '{raw}'"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("time '{raw}' out of 00:00..23:59 range"));
    }
    Ok(hour * 60 + minute)
}

pub fn normalize_quiet_hours(raw: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (start, end) = parse_quiet_hours(trimmed)?;
    Ok(Some(format!(
        "{:02}:{:02}-{:02}:{:02}",
        start / 60,
        start % 60,
        end / 60,
        end % 60
    )))
}

/// True when `minute_of_day` (`0..1440`) falls within `[start, end)`, supporting
/// overnight wrap-around ranges such as `22:00-06:00`.
pub fn time_in_quiet_window(start_min: u16, end_min: u16, minute_of_day: u16) -> bool {
    if start_min < end_min {
        minute_of_day >= start_min && minute_of_day < end_min
    } else {
        minute_of_day >= start_min || minute_of_day < end_min
    }
}

impl WorkerScheduleSettings {
    pub fn from_env() -> Self {
        let paused = enabled_env("WORKERS_PAUSED") || enabled_env("GALLERY_WORKERS_PAUSED");
        let quiet_raw = std::env::var("WORKERS_QUIET_HOURS")
            .ok()
            .or_else(|| std::env::var("GALLERY_QUIET_HOURS").ok());
        let quiet_hours = quiet_raw
            .as_deref()
            .and_then(|raw| normalize_quiet_hours(Some(raw)).ok().flatten());
        let quiet_hours_mode = match std::env::var("WORKERS_QUIET_HOURS_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "pause_in_window" => QuietHoursMode::PauseInWindow,
            _ => QuietHoursMode::OnlyInWindow,
        };
        Self {
            paused,
            quiet_hours,
            quiet_hours_mode,
            hash_max_mbps: env_hash_max_mbps(),
        }
    }

    pub fn is_in_quiet_window_at(&self, time: NaiveTime) -> bool {
        let Some(ref raw) = self.quiet_hours else {
            return false;
        };
        let Ok((start, end)) = parse_quiet_hours(raw) else {
            return false;
        };
        let minute_of_day = (time.hour() as u16) * 60 + (time.minute() as u16);
        time_in_quiet_window(start, end, minute_of_day)
    }

    pub fn allows_heavy_work_at(&self, time: NaiveTime) -> bool {
        if self.paused {
            return false;
        }
        if self.quiet_hours.is_none() {
            return true;
        }
        let in_window = self.is_in_quiet_window_at(time);
        match self.quiet_hours_mode {
            QuietHoursMode::OnlyInWindow => in_window,
            QuietHoursMode::PauseInWindow => !in_window,
        }
    }

    pub fn allows_heavy_work_now(&self) -> bool {
        self.allows_heavy_work_at(chrono::Local::now().time())
    }

    pub fn status_json(&self) -> Value {
        let now_time = chrono::Local::now().time();
        json!({
            "ok": true,
            "paused": self.paused,
            "quiet_hours": self.quiet_hours,
            "quiet_hours_mode": self.quiet_hours_mode,
            "hash_max_mbps": self.hash_max_mbps,
            "in_quiet_window": self.is_in_quiet_window_at(now_time),
            "heavy_work_allowed_now": self.allows_heavy_work_at(now_time),
        })
    }
}

pub fn load_worker_schedule(conn: &Connection) -> Result<WorkerScheduleSettings> {
    let mut parsed = load_json_setting_opt::<WorkerScheduleSettings>(conn, KEY_WORKER_SCHEDULE)?
        .unwrap_or_else(WorkerScheduleSettings::from_env);
    parsed.hash_max_mbps = parsed.hash_max_mbps.min(MAX_HASH_MBPS);
    if let Some(ref qh) = parsed.quiet_hours {
        parsed.quiet_hours = normalize_quiet_hours(Some(qh)).ok().flatten();
    }
    Ok(parsed)
}

pub fn save_worker_schedule(conn: &Connection, settings: &WorkerScheduleSettings) -> Result<()> {
    save_json_setting(conn, KEY_WORKER_SCHEDULE, settings)
}

/// Merge a partial or full JSON update into existing `WorkerScheduleSettings`.
pub fn merge_worker_schedule_update(
    existing: &WorkerScheduleSettings,
    patch: &Value,
) -> std::result::Result<WorkerScheduleSettings, String> {
    let Some(obj) = patch.as_object() else {
        return Err("worker schedule payload must be a JSON object".to_string());
    };
    let mut next = existing.clone();
    if let Some(paused) = obj.get("paused").and_then(Value::as_bool) {
        next.paused = paused;
    }
    if let Some(qh_val) = obj.get("quiet_hours") {
        if qh_val.is_null() {
            next.quiet_hours = None;
        } else if let Some(s) = qh_val.as_str() {
            next.quiet_hours = normalize_quiet_hours(Some(s))?;
        } else {
            return Err("quiet_hours must be a string in HH:MM-HH:MM format or null".to_string());
        }
    }
    if let Some(mode_val) = obj.get("quiet_hours_mode") {
        let Some(mode_str) = mode_val.as_str() else {
            return Err(
                "quiet_hours_mode must be 'only_in_window' or 'pause_in_window'".to_string(),
            );
        };
        next.quiet_hours_mode = match mode_str.trim() {
            "only_in_window" => QuietHoursMode::OnlyInWindow,
            "pause_in_window" => QuietHoursMode::PauseInWindow,
            other => {
                return Err(format!(
                    "invalid quiet_hours_mode '{other}'; expected 'only_in_window' or 'pause_in_window'"
                ));
            }
        };
    }
    if let Some(mbps_val) = obj.get("hash_max_mbps") {
        let Some(mbps) = mbps_val.as_u64() else {
            return Err("hash_max_mbps must be a non-negative integer".to_string());
        };
        next.hash_max_mbps = mbps.min(MAX_HASH_MBPS);
    }
    Ok(next)
}

#[derive(Clone, Default)]
pub struct WorkerStatus {
    inner: Arc<Mutex<BTreeMap<String, Value>>>,
    /// Set once when the status mutex is found poisoned. A poisoned lock must
    /// never kill the background loops: recover and keep recording, but keep
    /// health degraded until restart.
    poisoned: Arc<AtomicBool>,
    /// Single-flight gate shared between scheduled backups and `POST /api/backup`.
    backup_in_flight: Arc<AtomicBool>,
    /// Live background maintenance window and I/O throttle settings.
    schedule: Arc<Mutex<WorkerScheduleSettings>>,
}

/// Releases the shared database-backup single-flight lock on drop.
pub struct BackupFlightGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for BackupFlightGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

impl WorkerStatus {
    /// Claim the single-flight database backup slot. Returns `None` when a
    /// manual or scheduled backup is already in flight.
    pub fn try_claim_backup(&self) -> Option<BackupFlightGuard> {
        self.backup_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| BackupFlightGuard {
                flag: Arc::clone(&self.backup_in_flight),
            })
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Value>> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                if !self.poisoned.swap(true, Ordering::SeqCst) {
                    log_error!(
                        "workers: status mutex was poisoned; recovered, health stays degraded"
                    );
                }
                poisoned.into_inner()
            }
        }
    }

    pub fn record(&self, name: &str, running: bool, last: Value, next_at: Option<f64>) {
        self.lock().insert(
            name.to_string(),
            json!({"running": running, "last": last, "next_at": next_at}),
        );
    }

    pub fn snapshot(&self) -> Value {
        json!(self.lock().clone())
    }

    /// True when a panic poisoned the status mutex and the worker recovered.
    pub fn recovered_from_poison(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    pub fn is_backup_in_flight(&self) -> bool {
        self.backup_in_flight.load(Ordering::Acquire)
    }

    pub fn schedule_snapshot(&self) -> WorkerScheduleSettings {
        self.schedule
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_schedule(&self, schedule: WorkerScheduleSettings) {
        let mut guard = self
            .schedule
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = schedule;
    }
}

fn now() -> f64 {
    now_unix_secs()
}

fn interval_env(name: &str) -> Option<Duration> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            match trimmed.parse::<u64>() {
                Ok(seconds) if !trimmed.is_empty() && seconds > 0 => {
                    Some(Duration::from_secs(seconds))
                }
                Ok(_) => None,
                Err(_) => {
                    if !trimmed.is_empty() {
                        log_error!(
                            "workers: ignoring invalid {name}={value:?}; expected seconds, loop disabled"
                        );
                    }
                    None
                }
            }
        }
        Err(_) => None,
    }
}

fn enabled_env(name: &str) -> bool {
    env_bool(name, false)
}

fn heavy_work_skip_reason(schedule: &WorkerScheduleSettings) -> Option<Value> {
    if schedule.paused {
        Some(json!({"ok": true, "skipped": "paused"}))
    } else if !schedule.allows_heavy_work_now() {
        Some(json!({"ok": true, "skipped": "outside_maintenance_window"}))
    } else {
        None
    }
}

fn publish_task_status(event_bus: Option<&EventBus>, kind: &str, status: &str) {
    if let Some(bus) = event_bus {
        bus.publish_task(json!({"id": kind, "kind": kind, "status": status}));
    }
}

fn result_to_status_json(result: Result<Value>) -> Value {
    result.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}))
}

enum WorkerConn {
    Pooled(crate::db::PooledConn),
    Dedicated(rusqlite::Connection),
}

impl std::ops::Deref for WorkerConn {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        match self {
            WorkerConn::Pooled(conn) => conn,
            WorkerConn::Dedicated(conn) => conn,
        }
    }
}

/// Long-running background ticks (scan, hash, backup, Pawchive import) use a
/// dedicated writable connection so multi-minute tasks never starve the 6-slot
/// HTTP `DbPool`. In-memory or read-only pools fall back to `pool.get()`.
fn open_worker_conn(pool: &Arc<DbPool>) -> Result<WorkerConn> {
    let path = pool.db_path();
    if !pool.config().read_only && path != std::path::Path::new(":memory:") {
        return crate::db::open_writable_db(path).map(WorkerConn::Dedicated);
    }
    pool.get().map(WorkerConn::Pooled)
}

fn run_backup(pool: &Arc<DbPool>, status: &WorkerStatus) -> Result<Value> {
    let Some(_guard) = status.try_claim_backup() else {
        return Ok(json!({"ok": true, "skipped": "backup_active"}));
    };
    let conn = open_worker_conn(pool)?;
    let backup = create_db_backup(&conn)?;
    Ok(json!({"ok": true, "backup": backup}))
}

#[derive(Clone)]
struct WorkerCtx {
    pool: Arc<DbPool>,
    roots: MediaRoots,
    scan: Arc<ScanControl>,
    status: WorkerStatus,
    stats_gate: Arc<StatsRefreshGate>,
    event_bus: Option<EventBus>,
    notifications: Option<NotificationDispatcher>,
}

async fn run_blocking<F>(f: F) -> Result<Value>
where
    F: FnOnce() -> Result<Value> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|res| res)
}

pub fn spawn_configured_workers(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    scan: Arc<ScanControl>,
    status: WorkerStatus,
    stats_gate: Arc<StatsRefreshGate>,
) {
    spawn_configured_workers_with_events(pool, roots, scan, status, stats_gate, None, None);
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_configured_workers_with_events(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    scan: Arc<ScanControl>,
    status: WorkerStatus,
    stats_gate: Arc<StatsRefreshGate>,
    event_bus: Option<EventBus>,
    notifications: Option<NotificationDispatcher>,
) {
    let ctx = WorkerCtx {
        pool,
        roots,
        scan,
        status,
        stats_gate,
        event_bus,
        notifications,
    };
    spawn_pawchive_import_loop(ctx.clone());

    let scan_interval = interval_env("SCAN_INTERVAL");
    if let Some(interval) = scan_interval {
        spawn_scan_loop(ctx.clone(), interval);
    } else {
        ctx.status
            .record("scan", false, json!({"status": "disabled"}), None);
    }
    if enabled_env("SCAN_ON_START") {
        spawn_startup_scan(ctx.clone(), scan_interval.is_none());
    }

    if let Some(interval) = interval_env("HASH_INTERVAL") {
        let batch_size = env_parse::<i64>("HASH_BATCH_SIZE", crate::MAX_PAGINATION_LIMIT)
            .clamp(1, crate::MAX_PAGINATION_LIMIT);
        spawn_hash_loop(ctx.clone(), interval, batch_size);
    } else {
        ctx.status
            .record("hash", false, json!({"status": "disabled"}), None);
    }

    let backup_interval = interval_env("DB_BACKUP_INTERVAL");
    let backup_on_start = enabled_env("DB_BACKUP_ON_START");
    if backup_on_start || backup_interval.is_some() {
        let start_delay = Duration::from_secs(env_parse::<u64>("DB_BACKUP_START_DELAY", 0));
        spawn_backup_loop(ctx.clone(), backup_interval, backup_on_start, start_delay);
    } else {
        ctx.status
            .record("backup", false, json!({"status": "disabled"}), None);
    }

    spawn_pawchive_loop(ctx.clone());

    if let Some(interval) = ccip_preembed_interval() {
        spawn_ccip_preembed_loop(ctx, interval);
    } else {
        ctx.status
            .record("ccip_preembed", false, json!({"status": "disabled"}), None);
    }
}

const DEFAULT_CCIP_PREEMBED_INTERVAL: Duration = Duration::from_secs(120);
const CCIP_PREEMBED_IDLE_BATCH_SIZE: usize = 16;

fn ccip_preembed_interval() -> Option<Duration> {
    match std::env::var("CCIP_PREEMBED_INTERVAL") {
        Ok(_) => interval_env("CCIP_PREEMBED_INTERVAL"),
        Err(_) => Some(DEFAULT_CCIP_PREEMBED_INTERVAL),
    }
}

fn spawn_ccip_preembed_loop(ctx: WorkerCtx, interval: Duration) {
    ctx.status.record(
        "ccip_preembed",
        true,
        json!({"status": "waiting"}),
        Some(now() + interval.as_secs_f64()),
    );
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            let schedule = ctx.status.schedule_snapshot();
            let result = match heavy_work_skip_reason(&schedule) {
                Some(skipped) => Ok(skipped),
                None => {
                    let (pool, roots) = (Arc::clone(&ctx.pool), ctx.roots.clone());
                    run_blocking(move || {
                        let _io_prio = IoPriorityIdleGuard::enter();
                        let conn = open_worker_conn(&pool)?;
                        let report = crate::ml_embeddings_store::run_ccip_preembed_batch(
                            &conn,
                            &roots,
                            CCIP_PREEMBED_IDLE_BATCH_SIZE,
                        )?;
                        Ok(serde_json::to_value(report)?)
                    })
                    .await
                }
            };
            ctx.status.record(
                "ccip_preembed",
                true,
                result_to_status_json(result),
                Some(now() + interval.as_secs_f64()),
            );
        }
        ctx.status
            .record("ccip_preembed", false, json!({"status": "stopped"}), None);
    });
}

const PAWCHIVE_TICK: Duration = Duration::from_secs(60);

fn spawn_pawchive_import_loop(ctx: WorkerCtx) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            let (pool, roots, scan) = (
                Arc::clone(&ctx.pool),
                ctx.roots.clone(),
                Arc::clone(&ctx.scan),
            );
            let result = tokio::task::spawn_blocking(move || -> Result<usize> {
                let conn = open_worker_conn(&pool)?;
                let mut imported = 0;
                for post in crate::pawchive_import::pending_posts(&conn)? {
                    if scan.is_shutting_down() {
                        break;
                    }
                    imported +=
                        crate::pawchive_import::import_post(&conn, post, &roots, &scan, true)?;
                }
                Ok(imported)
            })
            .await;
            let last = match result {
                Ok(Ok(count)) => json!({"status":"idle","imported":count}),
                Ok(Err(error)) => json!({"status":"waiting","error":error.to_string()}),
                Err(error) => json!({"status":"error","error":error.to_string()}),
            };
            ctx.status.record("pawchive_import", true, last, None);
        }
        ctx.status
            .record("pawchive_import", false, json!({"status":"stopped"}), None);
    });
}

fn spawn_pawchive_loop(ctx: WorkerCtx) {
    ctx.status
        .record("pawchive", true, json!({"status": "idle"}), None);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(PAWCHIVE_TICK).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            if ctx.status.schedule_snapshot().paused {
                continue;
            }
            let check_pool = Arc::clone(&ctx.pool);
            let due = tokio::task::spawn_blocking(move || {
                let Ok(conn) = check_pool.get() else {
                    return false;
                };
                get_pawchive_settings(&conn)
                    .map(|s| s.enabled && pawchive_round_due(s.interval_hours))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if ctx.scan.is_shutting_down() {
                break;
            }
            if !due || !try_begin_pawchive_sync(SyncTrigger::Scheduled) {
                continue;
            }
            publish_task_status(ctx.event_bus.as_ref(), "pawchive_sync", "running");
            let outcome = run_pawchive_sync(
                Arc::clone(&ctx.pool),
                ctx.roots.clone(),
                SyncTrigger::Scheduled,
                None,
            )
            .await;
            let notify_counts = outcome.as_ref().ok().map(|s| {
                (
                    s["discovered_posts"].as_u64().unwrap_or(0),
                    s["downloaded_files"].as_u64().unwrap_or(0),
                )
            });
            let ok_flag = outcome.is_ok();
            finish_pawchive_sync(outcome);
            publish_task_status(
                ctx.event_bus.as_ref(),
                "pawchive_sync",
                if ok_flag { "completed" } else { "failed" },
            );
            if let (Some((discovered, downloaded)), Some(ref dispatcher), Some(ref bus)) =
                (notify_counts, &ctx.notifications, &ctx.event_bus)
            {
                if discovered > 0 || downloaded > 0 {
                    spawn_background_notification(
                        Arc::clone(&ctx.pool),
                        dispatcher.clone(),
                        bus.clone(),
                        NotificationEventKind::SubscriptionNew,
                        "pawchive_sync",
                        "订阅更新完成",
                        format!("发现 {discovered} 条新帖，下载 {downloaded} 个文件"),
                        json!({"discovered_posts": discovered, "downloaded_files": downloaded}),
                    );
                }
            }
        }
    });
}

fn notify_scan_outcome(ctx: &WorkerCtx, outcome: &Result<Value>) {
    let (Some(bus), Some(dispatcher)) = (ctx.event_bus.as_ref(), ctx.notifications.as_ref()) else {
        return;
    };
    let Ok(value) = outcome else {
        return;
    };
    if value.get("skipped").is_some() {
        return;
    }
    let scanned = value["scanned"].as_u64().unwrap_or(0);
    let added = value["added"].as_u64().unwrap_or(0);
    let candidates = value["candidates"].as_u64().unwrap_or(0);
    spawn_background_notification(
        Arc::clone(&ctx.pool),
        dispatcher.clone(),
        bus.clone(),
        NotificationEventKind::ScanDone,
        "scheduled_scan",
        "全库扫描完成",
        format!("已扫描 {scanned} 项，新增 {added} 项"),
        json!({"scanned": scanned, "added": added, "candidates": candidates}),
    );
    if candidates > 0 {
        spawn_background_notification(
            Arc::clone(&ctx.pool),
            dispatcher.clone(),
            bus.clone(),
            NotificationEventKind::ManualReview,
            "scan_candidates",
            "发现待人工核对项",
            format!("本次扫描产生 {candidates} 条待处理候选项"),
            json!({"candidates": candidates}),
        );
    }
}

async fn run_claimed_full_scan(ctx: &WorkerCtx, guard: crate::ScanSlotGuard) -> Result<Value> {
    publish_task_status(ctx.event_bus.as_ref(), "scan", "running");
    let (pool, roots, scan, gate) = (
        Arc::clone(&ctx.pool),
        ctx.roots.clone(),
        Arc::clone(&ctx.scan),
        Arc::clone(&ctx.stats_gate),
    );
    run_blocking(move || {
        let _slot = guard;
        let _io_prio = IoPriorityIdleGuard::enter();
        let conn = open_worker_conn(&pool)?;
        let res = run_full_library_scan_claimed(&conn, &roots, &scan);
        gate.refresh_after_work(&conn);
        res
    })
    .await
}

fn spawn_scan_loop(ctx: WorkerCtx, interval: Duration) {
    ctx.status.record(
        "scan",
        true,
        json!({"status": "waiting"}),
        Some(now() + interval.as_secs_f64()),
    );
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            let schedule = ctx.status.schedule_snapshot();
            let result = if let Some(skipped) = heavy_work_skip_reason(&schedule) {
                Ok(skipped)
            } else if let Some(guard) = ctx.scan.try_claim() {
                run_claimed_full_scan(&ctx, guard).await
            } else {
                Ok(json!({"ok": true, "skipped": "scan_active"}))
            };
            notify_scan_outcome(&ctx, &result);
            publish_task_status(
                ctx.event_bus.as_ref(),
                "scan",
                if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            );
            ctx.status.record(
                "scan",
                true,
                result_to_status_json(result),
                Some(now() + interval.as_secs_f64()),
            );
        }
    });
}

fn spawn_startup_scan(ctx: WorkerCtx, record_status: bool) {
    let delay = Duration::from_secs(env_parse::<u64>("SCAN_ON_START_DELAY", 0));
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if ctx.scan.is_shutting_down() || ctx.status.schedule_snapshot().paused {
            return;
        }
        let Some(guard) = ctx.scan.try_claim() else {
            return;
        };
        let result = run_claimed_full_scan(&ctx, guard).await;
        notify_scan_outcome(&ctx, &result);
        publish_task_status(
            ctx.event_bus.as_ref(),
            "scan",
            if result.is_ok() {
                "completed"
            } else {
                "failed"
            },
        );
        if record_status {
            ctx.status
                .record("scan", true, result_to_status_json(result), None);
        }
    });
}

fn spawn_hash_loop(ctx: WorkerCtx, interval: Duration, batch_size: i64) {
    ctx.status.record(
        "hash",
        true,
        json!({"status": "waiting"}),
        Some(now() + interval.as_secs_f64()),
    );
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            let schedule = ctx.status.schedule_snapshot();
            let result = if let Some(skipped) = heavy_work_skip_reason(&schedule) {
                Ok(skipped)
            } else if let Some(guard) = ctx.scan.try_claim() {
                let (pool, roots, gate, max_mbps) = (
                    Arc::clone(&ctx.pool),
                    ctx.roots.clone(),
                    Arc::clone(&ctx.stats_gate),
                    schedule.hash_max_mbps,
                );
                run_blocking(move || {
                    let _slot = guard;
                    let _io_prio = IoPriorityIdleGuard::enter();
                    let conn = open_worker_conn(&pool)?;
                    let res = run_hash_batch_with_budget_and_mbps(
                        &conn,
                        &roots,
                        batch_size,
                        HashCommitBudget::default(),
                        Some(max_mbps),
                    );
                    gate.refresh_after_work(&conn);
                    res
                })
                .await
            } else {
                Ok(json!({"ok": true, "skipped": "scan_active"}))
            };
            if result
                .as_ref()
                .ok()
                .is_some_and(|v| v.get("skipped").is_none())
            {
                publish_task_status(ctx.event_bus.as_ref(), "hash", "updated");
            }
            ctx.status.record(
                "hash",
                true,
                result_to_status_json(result),
                Some(now() + interval.as_secs_f64()),
            );
        }
    });
}

fn spawn_backup_loop(
    ctx: WorkerCtx,
    interval: Option<Duration>,
    on_start: bool,
    start_delay: Duration,
) {
    ctx.status.record(
        "backup",
        true,
        json!({"status": "waiting"}),
        if on_start {
            Some(now() + start_delay.as_secs_f64())
        } else {
            interval.map(|v| now() + v.as_secs_f64())
        },
    );
    tokio::spawn(async move {
        let notify_backup_err =
            |result: &Result<Value>, dedup_key: &str, title: &str, trigger: &str| {
                if let (Err(err), Some(dispatcher), Some(bus)) =
                    (result, &ctx.notifications, &ctx.event_bus)
                {
                    spawn_background_notification(
                        Arc::clone(&ctx.pool),
                        dispatcher.clone(),
                        bus.clone(),
                        NotificationEventKind::BackupFailed,
                        dedup_key,
                        title,
                        err.to_string(),
                        json!({"trigger": trigger}),
                    );
                }
            };
        if on_start {
            if !start_delay.is_zero() {
                tokio::time::sleep(start_delay).await;
            }
            if ctx.scan.is_shutting_down() {
                return;
            }
            let result = if ctx.status.schedule_snapshot().paused {
                Ok(json!({"ok": true, "skipped": "paused"}))
            } else {
                let (pool, status) = (Arc::clone(&ctx.pool), ctx.status.clone());
                run_blocking(move || run_backup(&pool, &status)).await
            };
            notify_backup_err(&result, "startup_backup", "数据库备份失败", "startup");
            ctx.status.record(
                "backup",
                true,
                result_to_status_json(result),
                interval.map(|v| now() + v.as_secs_f64()),
            );
        }
        let Some(interval) = interval else {
            return;
        };
        loop {
            tokio::time::sleep(interval).await;
            if ctx.scan.is_shutting_down() {
                break;
            }
            let schedule = ctx.status.schedule_snapshot();
            let result = match heavy_work_skip_reason(&schedule) {
                Some(skipped) => Ok(skipped),
                None => {
                    publish_task_status(ctx.event_bus.as_ref(), "backup", "running");
                    let (pool, status) = (Arc::clone(&ctx.pool), ctx.status.clone());
                    run_blocking(move || run_backup(&pool, &status)).await
                }
            };
            notify_backup_err(
                &result,
                "scheduled_backup",
                "定时数据库备份失败",
                "scheduled",
            );
            publish_task_status(
                ctx.event_bus.as_ref(),
                "backup",
                if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            );
            ctx.status.record(
                "backup",
                true,
                result_to_status_json(result),
                Some(now() + interval.as_secs_f64()),
            );
        }
    });
}

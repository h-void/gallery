//! Read-only Prometheus exposition (`GET /metrics`).
//!
//! Emits standard Prometheus text format (`0.0.4`) with process uptime,
//! library counts, hash queue depth, recycle entries, background worker
//! status, event bus telemetry, and notification delivery counters.
//!
//! Security boundary: never emit any filesystem path, database path, media
//! root path, artist name, or media filename in metric names, labels, or
//! comments.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use rusqlite::Connection;

use crate::event_bus::{EventBus, EventBusStats};
use crate::notifications::{NotificationDispatcher, NotificationStats};
use crate::task_summary::{build_task_summary, DimensionBackfillSnapshot};
use crate::{hash_status_response, WorkerStatus};

pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

const KNOWN_WORKERS: [&str; 5] = ["scan", "hash", "backup", "pawchive", "pawchive_import"];

#[derive(Debug, Clone, Default)]
pub struct MetricsSnapshot {
    pub uptime_seconds: f64,
    pub database_size_bytes: u64,
    pub items_total: u64,
    pub items_missing_total: u64,
    pub artists_total: u64,
    pub tags_total: u64,
    pub hash_queue_depth: u64,
    pub hash_items_by_status: BTreeMap<&'static str, u64>,
    pub hash_candidates_by_status: BTreeMap<&'static str, u64>,
    pub recycle_entries_by_status: BTreeMap<&'static str, u64>,
    pub worker_running: BTreeMap<&'static str, bool>,
    pub worker_has_error: BTreeMap<&'static str, bool>,
    pub workers_paused: bool,
    pub scan_running: bool,
    pub active_tasks: u64,
    pub event_bus: EventBusStats,
    pub notifications: NotificationStats,
    pub scrape_errors: u64,
}

fn query_count_u64(conn: &Connection, sql: &str, scrape_errors: &mut u64) -> u64 {
    match conn.query_row(sql, [], |row| row.get::<_, i64>(0)) {
        Ok(val) => val.max(0) as u64,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => 0,
        Err(_) => {
            *scrape_errors += 1;
            0
        }
    }
}

/// Collect a read-only metrics snapshot from SQLite and in-memory telemetry.
#[allow(clippy::too_many_arguments)]
pub fn collect_metrics(
    conn: Option<&Connection>,
    db_path: &Path,
    uptime_seconds: f64,
    scan_running: bool,
    workers: &WorkerStatus,
    dimension_backfill: &DimensionBackfillSnapshot,
    event_bus: &EventBus,
    notifications: &NotificationDispatcher,
    include_ml_runtime: bool,
) -> MetricsSnapshot {
    let mut snap = MetricsSnapshot {
        uptime_seconds: uptime_seconds.max(0.0),
        database_size_bytes: std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0),
        workers_paused: workers.schedule_snapshot().paused,
        scan_running,
        event_bus: event_bus.stats(),
        notifications: notifications.stats(),
        ..MetricsSnapshot::default()
    };

    for status in ["pending", "processing", "done", "error"] {
        snap.hash_items_by_status.insert(status, 0);
        snap.hash_candidates_by_status.insert(status, 0);
    }
    for status in ["recycled", "moving", "restored"] {
        snap.recycle_entries_by_status.insert(status, 0);
    }

    let worker_json = workers.snapshot();
    for worker in KNOWN_WORKERS {
        let entry = &worker_json[worker];
        let running = entry["running"].as_bool().unwrap_or(false);
        let has_error = entry["last"]["error"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
        snap.worker_running.insert(worker, running);
        snap.worker_has_error.insert(worker, has_error);
    }

    let summary = build_task_summary(
        conn,
        scan_running,
        workers,
        dimension_backfill,
        include_ml_runtime,
    );
    snap.active_tasks = summary.active_count as u64;

    if let Some(conn) = conn {
        snap.items_total = query_count_u64(
            conn,
            "SELECT COUNT(*) FROM items WHERE missing = 0",
            &mut snap.scrape_errors,
        );
        snap.items_missing_total = query_count_u64(
            conn,
            "SELECT COUNT(*) FROM items WHERE missing = 1",
            &mut snap.scrape_errors,
        );
        snap.artists_total = query_count_u64(
            conn,
            "SELECT COUNT(*) FROM artists WHERE COALESCE(missing, 0) = 0",
            &mut snap.scrape_errors,
        );
        snap.tags_total =
            query_count_u64(conn, "SELECT COUNT(*) FROM tags", &mut snap.scrape_errors);

        match hash_status_response(conn) {
            Ok(hash) => {
                let items_remaining =
                    hash["items"]["remaining"].as_i64().unwrap_or(0).max(0) as u64;
                let cand_remaining = hash["scan_candidates"]["remaining"]
                    .as_i64()
                    .unwrap_or(0)
                    .max(0) as u64;
                snap.hash_queue_depth = items_remaining.saturating_add(cand_remaining);
                for status in ["pending", "processing", "done", "error"] {
                    let item_c = hash["items"][status].as_i64().unwrap_or(0).max(0) as u64;
                    let cand_c =
                        hash["scan_candidates"][status].as_i64().unwrap_or(0).max(0) as u64;
                    snap.hash_items_by_status.insert(status, item_c);
                    snap.hash_candidates_by_status.insert(status, cand_c);
                }
            }
            Err(_) => {
                snap.scrape_errors += 1;
            }
        }

        match conn.prepare("SELECT status, COUNT(*) FROM recycle_entries GROUP BY status") {
            Ok(mut stmt) => {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                }) {
                    for row in rows.flatten() {
                        let count = row.1.max(0) as u64;
                        match row.0.as_str() {
                            "recycled" => {
                                snap.recycle_entries_by_status.insert("recycled", count);
                            }
                            "moving" => {
                                snap.recycle_entries_by_status.insert("moving", count);
                            }
                            "restored" => {
                                snap.recycle_entries_by_status.insert("restored", count);
                            }
                            _ => {}
                        }
                    }
                } else {
                    snap.scrape_errors += 1;
                }
            }
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") => {}
            Err(_) => {
                snap.scrape_errors += 1;
            }
        }
    } else {
        snap.scrape_errors += 1;
    }

    snap
}

fn write_metric<V: std::fmt::Display>(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    val: V,
) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    let _ = writeln!(out, "{name} {val}");
}

fn write_labeled<V: std::fmt::Display>(
    out: &mut String,
    name: &str,
    help: &str,
    label_key: &str,
    entries: impl IntoIterator<Item = (&'static str, V)>,
) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} gauge");
    for (k, v) in entries {
        let _ = writeln!(out, "{name}{{{label_key}=\"{k}\"}} {v}");
    }
}

/// Render a collected snapshot in Prometheus text exposition format 0.0.4.
/// Contains only numeric values and fixed static ASCII label keys/values.
pub fn render_prometheus(snap: &MetricsSnapshot) -> String {
    let mut out = String::with_capacity(2048);
    let b = |flag: bool| u8::from(flag);

    write_metric(
        &mut out,
        "gallery_process_uptime_seconds",
        "Seconds since the Gallery process initialized.",
        "gauge",
        format_args!("{:.3}", snap.uptime_seconds),
    );
    write_metric(
        &mut out,
        "gallery_database_size_bytes",
        "SQLite database file size in bytes.",
        "gauge",
        snap.database_size_bytes,
    );
    write_metric(
        &mut out,
        "gallery_items_total",
        "Active media items indexed in the library.",
        "gauge",
        snap.items_total,
    );
    write_metric(
        &mut out,
        "gallery_items_missing_total",
        "Library media items currently marked missing.",
        "gauge",
        snap.items_missing_total,
    );
    write_metric(
        &mut out,
        "gallery_artists_total",
        "Active artists indexed in the library.",
        "gauge",
        snap.artists_total,
    );
    write_metric(
        &mut out,
        "gallery_tags_total",
        "Total tags defined in the library.",
        "gauge",
        snap.tags_total,
    );
    write_metric(
        &mut out,
        "gallery_hash_queue_depth",
        "Remaining items and scan candidates awaiting BLAKE3 hashing or resolution.",
        "gauge",
        snap.hash_queue_depth,
    );

    write_labeled(
        &mut out,
        "gallery_hash_queue_items",
        "Active items partitioned by BLAKE3 hash status.",
        "status",
        snap.hash_items_by_status.iter().map(|(&k, &v)| (k, v)),
    );
    write_labeled(
        &mut out,
        "gallery_hash_queue_candidates",
        "Pending scan candidates partitioned by BLAKE3 hash status.",
        "status",
        snap.hash_candidates_by_status.iter().map(|(&k, &v)| (k, v)),
    );
    write_labeled(
        &mut out,
        "gallery_recycle_entries_total",
        "Recycle bin entries partitioned by status.",
        "status",
        snap.recycle_entries_by_status.iter().map(|(&k, &v)| (k, v)),
    );
    write_labeled(
        &mut out,
        "gallery_worker_running",
        "Background worker loop enabled/running state (1=running, 0=stopped).",
        "worker",
        snap.worker_running.iter().map(|(&k, &v)| (k, b(v))),
    );
    write_labeled(
        &mut out,
        "gallery_worker_has_error",
        "Whether a background worker recorded an error on its last tick (1=error, 0=ok).",
        "worker",
        snap.worker_has_error.iter().map(|(&k, &v)| (k, b(v))),
    );

    write_metric(
        &mut out,
        "gallery_workers_paused",
        "Whether scheduled background workers are manually paused (1=paused, 0=active).",
        "gauge",
        b(snap.workers_paused),
    );
    write_metric(
        &mut out,
        "gallery_scan_running",
        "Whether a scan or exclusive file operation is currently running.",
        "gauge",
        b(snap.scan_running),
    );
    write_metric(
        &mut out,
        "gallery_tasks_active",
        "Currently active background tasks reported in task summary.",
        "gauge",
        snap.active_tasks,
    );
    write_metric(
        &mut out,
        "gallery_event_bus_published_total",
        "Total events broadcast on the internal event bus.",
        "counter",
        snap.event_bus.published_total,
    );
    write_metric(
        &mut out,
        "gallery_event_bus_lagged_total",
        "Total events skipped by lagging SSE subscribers.",
        "counter",
        snap.event_bus.lagged_total,
    );
    write_metric(
        &mut out,
        "gallery_event_bus_subscribers",
        "Current active subscribers connected to the event bus.",
        "gauge",
        snap.event_bus.subscribers,
    );
    write_metric(
        &mut out,
        "gallery_notifications_sent_total",
        "Total notification deliveries that succeeded.",
        "counter",
        snap.notifications.sent_total,
    );
    write_metric(
        &mut out,
        "gallery_notifications_failed_total",
        "Total notification deliveries that failed.",
        "counter",
        snap.notifications.failed_total,
    );
    write_metric(
        &mut out,
        "gallery_notifications_suppressed_total",
        "Total notifications suppressed by cooldown deduplication.",
        "counter",
        snap.notifications.suppressed_total,
    );
    write_metric(
        &mut out,
        "gallery_metrics_scrape_errors_total",
        "Non-fatal internal query errors encountered while collecting metrics.",
        "gauge",
        snap.scrape_errors,
    );

    out
}

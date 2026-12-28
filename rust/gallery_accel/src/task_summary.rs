//! Unified background task aggregator backing `GET /api/tasks/summary`.
//!
//! Aggregates full-library scan, BLAKE3 hash queue, dimension backfill,
//! database backup, AI runtime preparation, character tag import, Pawchive
//! subscription sync, and Netdisk bridge tasks into a single normalized shape
//! without leaking filesystem paths.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::now_unix_secs;
use crate::netdisk::{list_bridge_tasks, BRIDGE_TASK_REMOVED, BRIDGE_TASK_SETTLED};
use crate::{
    get_character_import_job, get_scan_state, hash_status_response, pawchive_sync_status,
    WorkerStatus,
};

#[derive(Debug, Clone, Default)]
pub struct DimensionBackfillSnapshot {
    pub running: bool,
    pub processed: u64,
    pub updated: u64,
    pub failed: u64,
    pub remaining: u64,
    pub complete: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub progress: Option<f64>,
    pub current: u64,
    pub total: u64,
    pub detail: String,
    pub updated_at: f64,
    pub tab: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskSummary {
    pub ok: bool,
    pub active_count: usize,
    pub paused: bool,
    pub tasks: Vec<TaskEntry>,
}

impl TaskEntry {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: impl Into<String>,
        kind: &str,
        title: impl Into<String>,
        status: &str,
        current: u64,
        total: u64,
        progress: Option<f64>,
        detail: impl Into<String>,
        updated_at: f64,
        tab: &str,
    ) -> Self {
        Self {
            id: id.into(),
            kind: kind.to_string(),
            title: title.into(),
            status: status.to_string(),
            progress,
            current,
            total,
            detail: detail.into(),
            updated_at,
            tab: tab.to_string(),
        }
    }
}

fn ratio_progress(current: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| (current as f64 / total as f64).clamp(0.0, 1.0))
}

fn parse_rfc3339_epoch(ts: Option<&str>, fallback: f64) -> f64 {
    ts.and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.timestamp() as f64)
        .unwrap_or(fallback)
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "running" | "pending")
}

/// Build the unified background task summary from live in-process state and
/// lightweight SQLite snapshots. Never exposes local filesystem paths.
pub fn build_task_summary(
    conn: Option<&Connection>,
    scan_running: bool,
    workers: &WorkerStatus,
    dimension_backfill: &DimensionBackfillSnapshot,
    include_ml_runtime: bool,
) -> TaskSummary {
    let now = now_unix_secs();
    let worker_snapshot = workers.snapshot();
    let paused = workers.schedule_snapshot().paused;
    let mut tasks: Vec<TaskEntry> = Vec::new();

    // 1. Full-library / folder scan
    if let Some(conn) = conn {
        if let Ok(scan_state) = get_scan_state(conn) {
            let raw_status = scan_state["status"].as_str().unwrap_or("idle");
            let phase = scan_state["phase"].as_str().unwrap_or("").trim();
            let scanned = scan_state["scanned_count"].as_i64().unwrap_or(0).max(0) as u64;
            let total = scan_state["total_estimate"].as_i64().unwrap_or(0).max(0) as u64;
            let updated_at = scan_state["updated_at"].as_f64().unwrap_or(now);
            let worker_err = worker_snapshot["scan"]["last"]["error"].as_str();
            let status = if scan_running || raw_status == "running" {
                "running"
            } else if matches!(raw_status, "failed" | "error") || worker_err.is_some() {
                "failed"
            } else if matches!(raw_status, "completed" | "done") {
                "completed"
            } else if paused {
                "paused"
            } else {
                "idle"
            };
            if matches!(status, "running" | "failed") || (status == "completed" && scanned > 0) {
                let detail = worker_err
                    .or_else(|| (!phase.is_empty()).then_some(phase))
                    .unwrap_or(if status == "running" {
                        "scanning"
                    } else {
                        status
                    });
                tasks.push(TaskEntry::new(
                    "scan",
                    "scan",
                    "全库扫描",
                    status,
                    scanned,
                    total,
                    ratio_progress(scanned, total),
                    detail,
                    updated_at,
                    "overview",
                ));
            }
        }
    } else if scan_running {
        tasks.push(TaskEntry::new(
            "scan",
            "scan",
            "全库扫描",
            "running",
            0,
            0,
            None,
            "scanning",
            now,
            "overview",
        ));
    }

    // 2. BLAKE3 hash queue
    if let Some(hs) = conn.and_then(|c| hash_status_response(c).ok()) {
        let g = |sec: &str, k: &str| hs[sec][k].as_i64().unwrap_or(0).max(0) as u64;
        let remaining = g("items", "remaining").saturating_add(g("scan_candidates", "remaining"));
        let total = g("items", "total").saturating_add(g("scan_candidates", "total"));
        let done = g("items", "done").min(total);
        let worker_err = worker_snapshot["hash"]["last"]["error"].as_str();
        let hash_running = worker_snapshot["hash"]["running"]
            .as_bool()
            .unwrap_or(false);
        if remaining > 0 || worker_err.is_some() {
            let status = if worker_err.is_some() {
                "failed"
            } else if paused {
                "paused"
            } else if hash_running {
                "running"
            } else {
                "pending"
            };
            let detail = worker_err
                .map(str::to_string)
                .unwrap_or_else(|| format!("待处理 {remaining} 项"));
            tasks.push(TaskEntry::new(
                "hash",
                "hash",
                "BLAKE3 哈希校验",
                status,
                done,
                total,
                ratio_progress(done, total),
                detail,
                now,
                "overview",
            ));
        }
    }

    // 3. Dimension backfill
    if dimension_backfill.running
        || dimension_backfill.processed > 0
        || dimension_backfill.error.is_some()
        || dimension_backfill.complete
    {
        let total = dimension_backfill
            .processed
            .saturating_add(dimension_backfill.remaining);
        let status = if dimension_backfill.running {
            "running"
        } else if dimension_backfill.error.is_some() {
            "failed"
        } else if dimension_backfill.complete {
            "completed"
        } else {
            "idle"
        };
        let detail = dimension_backfill.error.clone().unwrap_or_else(|| {
            format!(
                "已更新 {}，失败 {}，剩余 {}",
                dimension_backfill.updated, dimension_backfill.failed, dimension_backfill.remaining
            )
        });
        tasks.push(TaskEntry::new(
            "dimensions",
            "dimensions",
            "尺寸补全",
            status,
            dimension_backfill.processed,
            total,
            ratio_progress(dimension_backfill.processed, total),
            detail,
            now,
            "overview",
        ));
    }

    // 4. Database backup
    let backup_in_flight = workers.is_backup_in_flight();
    let backup_err = worker_snapshot["backup"]["last"]["error"].as_str();
    if backup_in_flight || backup_err.is_some() {
        let status = if backup_in_flight {
            "running"
        } else {
            "failed"
        };
        let detail = backup_err.unwrap_or("正在执行在线数据库备份");
        tasks.push(TaskEntry::new(
            "backup",
            "backup",
            "数据库备份",
            status,
            0,
            0,
            None,
            detail,
            now,
            "overview",
        ));
    }

    // 5. AI runtime preparation
    if include_ml_runtime {
        if let Some(conn) = conn {
            let ml = crate::runtime_prepare::ml_runtime_status(conn);
            let model_state = ml["model_status"]["state"].as_str().unwrap_or("");
            let cuda_state = ml["cuda_status"]["state"].as_str().unwrap_or("");
            let last_error = ml["last_error"].as_str();
            let active = ml["download_in_progress"].as_bool().unwrap_or(false)
                || model_state == "downloading"
                || cuda_state == "downloading";
            if active || last_error.is_some() {
                let current = ml["model_status"]["downloaded_bytes"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(ml["cuda_status"]["downloaded_bytes"].as_u64().unwrap_or(0));
                let total = ml["model_status"]["total_bytes"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(ml["cuda_status"]["total_bytes"].as_u64().unwrap_or(0));
                let detail = last_error
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("model={model_state}, cuda={cuda_state}"));
                tasks.push(TaskEntry::new(
                    "ml_runtime",
                    "ml_runtime",
                    "AI 运行时准备",
                    if active { "running" } else { "failed" },
                    current,
                    total,
                    ratio_progress(current, total),
                    detail,
                    now,
                    "overview",
                ));
            }
        }
    }

    // 6. Character tag import job
    {
        let job = get_character_import_job();
        let raw_status = job["status"].as_str().unwrap_or("idle");
        if raw_status != "idle" && !raw_status.is_empty() {
            let processed = job["processed"].as_u64().unwrap_or(0);
            let total = job["total"].as_u64().unwrap_or(0);
            let added = job["added"].as_u64().unwrap_or(0);
            let added_refs = job["added_references"].as_u64().unwrap_or(0);
            let current_tag = job["current_tag"].as_str().unwrap_or("").trim();
            let failure = job["first_failure_reason"].as_str().unwrap_or("").trim();
            let status = match raw_status {
                "done" | "completed" => "completed",
                "cancelled" | "canceled" => "cancelled",
                "failed" | "error" => "failed",
                other => other,
            };
            let detail = if !failure.is_empty() && status == "failed" {
                failure.to_string()
            } else if !current_tag.is_empty() && is_active_status(status) {
                format!("正在处理：{current_tag}")
            } else {
                format!("新增 {added} 角色 / {added_refs} 参考图")
            };
            let updated_at = job["finished_at"]
                .as_f64()
                .or_else(|| job["started_at"].as_f64())
                .or_else(|| job["created_at"].as_f64())
                .unwrap_or(now);
            tasks.push(TaskEntry::new(
                "character_import",
                "character_import",
                "角色标签导入",
                status,
                processed,
                total,
                ratio_progress(processed, total),
                detail,
                updated_at,
                "characters",
            ));
        }
    }

    // 7. Pawchive subscription sync
    {
        let sync = pawchive_sync_status();
        if sync.running || sync.last_error.is_some() || sync.finished_at.is_some() {
            let status = if sync.running {
                "running"
            } else if sync.last_error.is_some() {
                "failed"
            } else {
                "completed"
            };
            let trigger = sync.trigger.as_deref().unwrap_or("sync");
            let detail = if let Some(err) = sync.last_error.as_deref() {
                err.to_string()
            } else if sync.running {
                format!("订阅同步运行中 ({trigger})")
            } else if let Some(summary) = sync.last_summary.as_ref() {
                format!(
                    "发现 {} 帖，下载 {} 文件",
                    summary["discovered_posts"].as_u64().unwrap_or(0),
                    summary["downloaded_files"].as_u64().unwrap_or(0)
                )
            } else {
                format!("最近同步完成 ({trigger})")
            };
            let updated_at = parse_rfc3339_epoch(
                sync.finished_at.as_deref().or(sync.started_at.as_deref()),
                now,
            );
            tasks.push(TaskEntry::new(
                "pawchive_sync",
                "pawchive_sync",
                "订阅同步",
                status,
                0,
                0,
                None,
                detail,
                updated_at,
                "downloads",
            ));
        }
    }

    // 8. Netdisk bridge active jobs
    if let Some(bridge_tasks) = conn.and_then(|c| list_bridge_tasks(c, 20).ok()) {
        for bt in bridge_tasks
            .into_iter()
            .filter(|t| t.state != BRIDGE_TASK_SETTLED && t.state != BRIDGE_TASK_REMOVED)
            .take(10)
        {
            let status = if bt.state == "submitted" {
                "running"
            } else {
                "pending"
            };
            let total = bt.expected.len().max(bt.links.len()) as u64;
            tasks.push(TaskEntry::new(
                format!("netdisk:{}", bt.task_id),
                "netdisk",
                format!("网盘任务 {}", bt.task_id),
                status,
                0,
                total,
                None,
                format!("状态：{}", bt.state),
                now,
                "downloads",
            ));
        }
    }

    let active_count = tasks.iter().filter(|t| is_active_status(&t.status)).count();
    TaskSummary {
        ok: true,
        active_count,
        paused,
        tasks,
    }
}

pub fn task_summary_value(summary: &TaskSummary) -> Value {
    serde_json::to_value(summary).unwrap_or_else(|_| {
        serde_json::json!({
            "ok": true,
            "active_count": summary.active_count,
            "paused": summary.paused,
            "tasks": [],
        })
    })
}

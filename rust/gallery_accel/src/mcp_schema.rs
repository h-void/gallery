//! Schema initializer for MCP settings and approval queue tables.
//!
//! Kept inside `gallery_accel` so `db::ensure_writable_startup_schema` can
//! bootstrap these tables without depending on `gallery_server` and without
//! modifying `db.rs`'s `CREATE INDEX` set checked by `tests/test_db_index_lifecycle.py`.

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::db::table_has_column;

/// Compute a deterministic BLAKE3 hex digest over canonical precondition snapshot JSON.
pub fn compute_precondition_digest(canonical_snapshot_json: &str) -> String {
    blake3::hash(canonical_snapshot_json.as_bytes())
        .to_hex()
        .to_string()
}

pub fn ensure_mcp_approval_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS agent_approval_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            action_type TEXT NOT NULL,
            summary TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            preview_json TEXT NOT NULL DEFAULT '{}',
            status TEXT NOT NULL CHECK(status IN ('pending','approved','rejected','executed','failed')),
            requested_by TEXT NOT NULL DEFAULT 'mcp-agent',
            created_at TEXT NOT NULL,
            decided_at TEXT,
            executed_at TEXT,
            result_json TEXT,
            error_message TEXT,
            precondition_digest TEXT,
            precondition_snapshot_json TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_agent_approval_queue_status_created
            ON agent_approval_queue(status, id DESC);",
    )
    .context("create MCP approval queue tables")?;

    // Idempotent OCC precondition column migration for existing databases.
    if !table_has_column(conn, "agent_approval_queue", "precondition_digest")? {
        conn.execute(
            "ALTER TABLE agent_approval_queue ADD COLUMN precondition_digest TEXT",
            [],
        )
        .context("add precondition_digest column to agent_approval_queue")?;
    }
    if !table_has_column(conn, "agent_approval_queue", "precondition_snapshot_json")? {
        conn.execute(
            "ALTER TABLE agent_approval_queue ADD COLUMN precondition_snapshot_json TEXT",
            [],
        )
        .context("add precondition_snapshot_json column to agent_approval_queue")?;
    }
    Ok(())
}

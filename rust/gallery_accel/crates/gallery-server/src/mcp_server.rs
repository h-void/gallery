//! Native Rust Streamable HTTP Model Context Protocol (MCP) server (JSON-RPC 2.0,
//! MCP `2025-03-26` + `2024-11-05`). Destructive tools (`propose_recycle_items`,
//! `propose_archive_execute`) are unconditionally forced into `agent_approval_queue`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::agent_approvals::{
    enqueue_approval_with_roots, execute_action_payload, is_enforced_approval_action,
    list_approvals, load_mcp_settings, pending_approvals_count, ACTION_ARCHIVE_EXECUTE,
    ACTION_CLUSTER_COMMIT, ACTION_RECYCLE_ITEMS, ACTION_SET_ITEM_DATE, ACTION_TAG_ITEMS,
};
use crate::routes::AppState;
use gallery_accel::media_roots::MediaRoots;
use gallery_accel::model_config::{extend_json_object, lock_unpoison};

pub const MCP_PROTOCOL_VERSION_LATEST: &str = "2025-03-26";
pub const MCP_PROTOCOL_VERSION_LEGACY: &str = "2024-11-05";
pub const MCP_SERVER_NAME: &str = "gallery-accel";
pub const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;
pub const MCP_SERVER_DISABLED_ERROR: i64 = -32000;
pub const MCP_RESOURCE_NOT_FOUND_ERROR: i64 = -32002;

pub const RESOURCE_OVERVIEW_URI: &str = "gallery://overview";
pub const RESOURCE_ARTISTS_URI: &str = "gallery://artists";
pub const RESOURCE_APPROVALS_PENDING_URI: &str = "gallery://approvals/pending";

const MAX_JSONRPC_BATCH_SIZE: usize = 64;
const MAX_SESSION_STORE_ENTRIES: usize = 512;
const MAX_RECYCLE_PROPOSAL_ITEMS: usize = 500;
const MAX_BATCH_PROPOSAL_ITEMS: usize = 5000;

#[derive(Default)]
struct SessionStoreInner {
    active: HashMap<String, Instant>,
    terminated: VecDeque<String>,
    terminated_set: HashSet<String>,
}

/// Bounded in-memory session tracker for `Mcp-Session-Id`.
#[derive(Default)]
pub struct McpSessionStore {
    inner: Mutex<SessionStoreInner>,
}

impl McpSessionStore {
    pub fn create_session(&self, _protocol_version: String) -> String {
        let id = Uuid::new_v4().to_string();
        let mut g = lock_unpoison(&self.inner);
        if g.active.len() >= MAX_SESSION_STORE_ENTRIES {
            if let Some(oldest) = g
                .active
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                g.active.remove(&oldest);
            }
        }
        g.active.insert(id.clone(), Instant::now());
        id
    }

    pub fn mark_initialized(&self, session_id: &str) {
        if let Some(ts) = lock_unpoison(&self.inner).active.get_mut(session_id) {
            *ts = Instant::now();
        }
    }

    pub fn is_terminated(&self, session_id: &str) -> bool {
        lock_unpoison(&self.inner)
            .terminated_set
            .contains(session_id)
    }

    pub fn terminate_session(&self, session_id: &str) -> bool {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut g = lock_unpoison(&self.inner);
        let existed = g.active.remove(trimmed).is_some();
        if g.terminated_set.insert(trimmed.into()) {
            g.terminated.push_back(trimmed.into());
            if g.terminated.len() > MAX_SESSION_STORE_ENTRIES {
                if let Some(old) = g.terminated.pop_front() {
                    g.terminated_set.remove(&old);
                }
            }
        }
        existed
    }
}

pub fn session_store() -> &'static McpSessionStore {
    static STORE: OnceLock<McpSessionStore> = OnceLock::new();
    STORE.get_or_init(McpSessionStore::default)
}

/// HTTP-level representation of an MCP Streamable HTTP JSON-RPC response.
#[derive(Debug)]
pub enum McpHttpOutcome {
    Json {
        status_bad_request: bool,
        body: Value,
        session_id: Option<String>,
    },
    Accepted {
        session_id: Option<String>,
    },
}

#[derive(Debug)]
struct RpcError(i64, String);
type RpcResult<T = Value> = std::result::Result<T, RpcError>;

fn rpc_err(code: i64, msg: impl Into<String>) -> RpcError {
    RpcError(code, msg.into())
}
fn bad_params(msg: impl Into<String>) -> RpcError {
    RpcError(JSONRPC_INVALID_PARAMS, msg.into())
}

pub fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// Entry point for `POST /mcp` raw JSON body handling (single object or batch).
pub async fn handle_mcp_raw_body(
    state: &AppState,
    incoming_session_id: Option<&str>,
    raw_body: &[u8],
) -> McpHttpOutcome {
    match serde_json::from_slice(raw_body) {
        Ok(val) => handle_mcp_value(state, incoming_session_id, val).await,
        Err(err) => McpHttpOutcome::Json {
            status_bad_request: true,
            body: jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("Parse error: {err}"),
            ),
            session_id: incoming_session_id.map(str::to_string),
        },
    }
}

/// Handle an already-parsed JSON-RPC 2.0 single request or batch array.
pub async fn handle_mcp_value(
    state: &AppState,
    incoming_session_id: Option<&str>,
    payload: Value,
) -> McpHttpOutcome {
    let mut sid = incoming_session_id.map(str::to_string);
    let ok_json = |body, session_id| McpHttpOutcome::Json {
        status_bad_request: false,
        body,
        session_id,
    };
    let invalid =
        |msg: String, s| ok_json(jsonrpc_error(Value::Null, JSONRPC_INVALID_REQUEST, msg), s);
    let (items, is_batch) = match payload {
        Value::Object(obj) => (vec![Value::Object(obj)], false),
        Value::Array(arr) if arr.is_empty() => {
            return invalid("Invalid Request: batch array must not be empty".into(), sid);
        }
        Value::Array(arr) if arr.len() > MAX_JSONRPC_BATCH_SIZE => {
            return invalid(
                format!(
                    "Invalid Request: batch exceeds maximum of {MAX_JSONRPC_BATCH_SIZE} messages"
                ),
                sid,
            );
        }
        Value::Array(arr) => (arr, true),
        _ => {
            return invalid(
                "Invalid Request: payload must be a JSON object or non-empty array".into(),
                sid,
            )
        }
    };
    let mut responses = Vec::with_capacity(items.len());
    for item in items {
        let (resp, new_sid) = dispatch_single_rpc(state, sid.as_deref(), item).await;
        sid = new_sid.or(sid);
        responses.extend(resp);
    }
    if responses.is_empty() {
        McpHttpOutcome::Accepted { session_id: sid }
    } else if is_batch {
        ok_json(Value::Array(responses), sid)
    } else {
        ok_json(responses.remove(0), sid)
    }
}

async fn dispatch_single_rpc(
    state: &AppState,
    session_id: Option<&str>,
    raw: Value,
) -> (Option<Value>, Option<String>) {
    let invalid = |id, msg| (Some(jsonrpc_error(id, JSONRPC_INVALID_REQUEST, msg)), None);
    let Some(obj) = raw.as_object() else {
        return invalid(Value::Null, "Invalid Request: entry must be a JSON object");
    };
    let has_id = obj.contains_key("id");
    let id_val = obj.get("id").cloned().unwrap_or(Value::Null);
    if has_id && !matches!(id_val, Value::Null | Value::String(_) | Value::Number(_)) {
        return invalid(
            Value::Null,
            "Invalid Request: 'id' must be a string, number, or null",
        );
    }
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(id_val, "Invalid Request: 'jsonrpc' must be '2.0'");
    }
    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
    else {
        return invalid(
            id_val,
            "Invalid Request: 'method' must be a non-empty string",
        );
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let mut created_sid = None;
    let outcome: RpcResult = match method {
        "initialize" => {
            let negotiated = match params.get("protocolVersion").and_then(Value::as_str) {
                Some(MCP_PROTOCOL_VERSION_LEGACY) => MCP_PROTOCOL_VERSION_LEGACY,
                _ => MCP_PROTOCOL_VERSION_LATEST,
            };
            created_sid = Some(session_store().create_session(negotiated.into()));
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": { "tools": {}, "resources": {} },
                "serverInfo": { "name": MCP_SERVER_NAME, "version": MCP_SERVER_VERSION },
                "instructions": "Gallery native MCP server. Read-only tools execute immediately; mutating and destructive tools create pending entries in the Gallery human approval queue unless explicitly configured otherwise."
            }))
        }
        "notifications/initialized" => {
            if let Some(sid) = session_id {
                session_store().mark_initialized(sid);
            }
            Ok(json!({}))
        }
        "notifications/cancelled" | "notifications/roots/list_changed" | "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_definitions() })),
        "tools/call" => handle_tools_call(state, params).await,
        "resources/list" => Ok(json!({ "resources": mcp_resource_definitions() })),
        "resources/read" => handle_resources_read(state, params).await,
        other if !has_id && other.starts_with("notifications/") => Ok(json!({})),
        other => Err(rpc_err(
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    };
    let reply = has_id.then(|| match outcome {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id_val, "result": res }),
        Err(RpcError(code, msg)) => jsonrpc_error(id_val, code, msg),
    });
    (reply, created_sid)
}

/// Static catalog of exposed MCP resources (`resources/list`).
pub fn mcp_resource_definitions() -> Vec<Value> {
    [
        (RESOURCE_OVERVIEW_URI, "Gallery Overview", "Library totals (items, artists, tags, characters), hash queue status, unorganized backlog, and pending agent approval count."),
        (RESOURCE_ARTISTS_URI, "Gallery Artists", "Indexed artists with item counts and folder paths."),
        (RESOURCE_APPROVALS_PENDING_URI, "Pending Agent Approvals", "Pending agent-proposed write or destructive operations awaiting human approval."),
    ]
    .into_iter()
    .map(|(uri, name, description)| {
        json!({ "uri": uri, "name": name, "description": description, "mimeType": "application/json" })
    })
    .collect()
}

async fn handle_resources_read(state: &AppState, params: Value) -> RpcResult {
    let uri = params
        .as_object()
        .ok_or_else(|| bad_params("resources/read params must be an object containing 'uri'"))?
        .get("uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| bad_params("resources/read requires a non-empty string 'uri'"))?
        .to_string();
    if !matches!(
        uri.as_str(),
        RESOURCE_OVERVIEW_URI | RESOURCE_ARTISTS_URI | RESOURCE_APPROVALS_PENDING_URI
    ) {
        return Err(rpc_err(
            MCP_RESOURCE_NOT_FOUND_ERROR,
            format!("resource not found: {uri}"),
        ));
    }
    let uri_db = uri.clone();
    let data = run_db(state, "resource read", move |conn| match uri_db.as_str() {
        RESOURCE_OVERVIEW_URI => build_gallery_overview(conn),
        RESOURCE_ARTISTS_URI => {
            let artists = gallery_accel::artists::artists_response(conn)?;
            let total = artists.as_array().map_or(0, Vec::len);
            Ok(json!({ "artists": *artists, "total": total }))
        }
        _ => list_approvals(conn, Some("pending"), Some(100), Some(0)).map_err(Into::into),
    })
    .await?;
    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    Ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }] }))
}

macro_rules! mcp_prop {
    (str) => { json!({ "type": "string" }) };
    (str $d:expr) => { json!({ "type": "string", "description": $d }) };
    (nstr $d:expr) => { json!({ "type": ["string", "null"], "description": $d }) };
    (bool) => { json!({ "type": "boolean" }) };
    (bool $d:expr) => { json!({ "type": "boolean", "default": $d }) };
    (enum [$($v:expr),+]) => { json!({ "type": "string", "enum": [$($v),+] }) };
    (enum [$($v:expr),+], $d:expr) => { json!({ "type": "string", "enum": [$($v),+], "default": $d }) };
    (int $min:expr) => { json!({ "type": "integer", "minimum": $min }) };
    (int $min:expr, def $d:expr) => { json!({ "type": "integer", "minimum": $min, "default": $d }) };
    (int $min:expr, $max:expr, $d:expr) => { json!({ "type": "integer", "minimum": $min, "maximum": $max, "default": $d }) };
    (sarr) => { json!({ "type": "array", "items": { "type": "string" } }) };
    (sarr $d:expr) => { json!({ "type": "array", "items": { "type": "string" }, "description": $d }) };
    (parr $m:expr) => { json!({ "type": "array", "items": { "type": "string", "minLength": 1 }, "maxItems": $m }) };
    (oarr) => { json!({ "type": "array", "items": { "type": "object" } }) };
    (iarr) => { json!({ "type": "array", "items": { "type": "integer", "minimum": 1 } }) };
    (iarr max $m:expr) => { json!({ "type": "array", "items": { "type": "integer", "minimum": 1 }, "maxItems": $m }) };
    (iarr $min:expr, $m:expr) => { json!({ "type": "array", "items": { "type": "integer", "minimum": 1 }, "minItems": $min, "maxItems": $m }) };
}

macro_rules! mcp_tools {
    ($( $kind:ident $name:literal => $desc:literal { $( $k:literal : $p:ident $( ( $($a:tt)* ) )? ),* $(,)? } [$($req:literal),*] ),+ $(,)?) => {
        vec![$({
            let (ro, destr) = match stringify!($kind) {
                "read" => (true, false),
                "destroy" => (false, true),
                _ => (false, false),
            };
            let mut props = Map::from_iter([$( ($k.into(), mcp_prop!($p $( $($a)* )?)) ),*]);
            if !ro {
                props.insert("reason".into(), json!({ "type": "string" }));
                props.insert("requested_by".into(), json!({ "type": "string" }));
            }
            let mut schema = json!({ "type": "object", "properties": props, "additionalProperties": false });
            let req: &[&str] = &[$($req),*];
            if !req.is_empty() {
                schema["required"] = json!(req);
            }
            json!({
                "name": $name, "description": $desc, "inputSchema": schema,
                "annotations": { "readOnlyHint": ro, "destructiveHint": destr, "idempotentHint": ro, "openWorldHint": false }
            })
        }),+]
    };
}

/// Strongly-typed JSON Schema tool definitions (`tools/list`).
pub fn mcp_tool_definitions() -> Vec<Value> {
    mcp_tools![
        read "gallery_overview" => "Return a read-only overview of the Gallery library: item/artist/tag totals, BLAKE3 hash queue status, unorganized character backlog summary, and pending agent approval count." {} [],
        read "list_artists" => "List indexed artists with optional keyword filtering (supports Chinese/pinyin substring match) and pagination." {
            "q": str("Optional search keyword matched against artist name, pinyin, or path."),
            "limit": int(1, 500, 50),
            "offset": int(0, def 0),
            "include_missing": bool(false),
        } [],
        read "search_items" => "Search and paginate library items by artist, tags, media type, keyword, untagged/favorite/duplicate filters." {
            "artist_id": int(1),
            "tags": sarr("Filter items matching tag name(s)."),
            "media_type": enum(["image", "video", "archive", "source", "text"]),
            "q": str("Keyword search across file name, folder name, and tags."),
            "untagged": bool,
            "favorite_only": bool,
            "duplicates_only": bool,
            "sort": str,
            "limit": int(1, 200, 50),
            "offset": int(0, def 0),
        } [],
        read "get_item_detail" => "Return full metadata for a single item by item_id, including file path, dimensions, tags, dates, favorite status, and content hash." {
            "item_id": int(1),
        } ["item_id"],
        read "list_tags" => "List character/custom tags for a specific artist or search tags across the entire library." {
            "artist_id": int(1),
            "q": str("Optional tag or artist keyword filter."),
            "limit": int(1, 500, 100),
        } [],
        read "cluster_backlog" => "Return pure-SQLite backlog of artists with unorganized image/video items awaiting character clustering (zero ONNX cost)." {
            "limit": int(1, 500, 50),
            "ignore_tags": sarr,
        } [],
        read "archive_preview" => "Read-only preview of existing folder rename/archive plans for one artist or the whole library without touching disk." {
            "artist_id": int(1),
            "status": enum(["draft", "confirmed", "done", "failed"]),
            "limit": int(1, 500, 100),
        } [],
        read "pawchive_daily_summary" => "Return a read-only daily or rolling-hours Pawchive automatic download digest (totals, per-artist counts, discovered/downloaded posts, external netdisk posts, failed files, sync runs, sample preview URLs, and ready-to-send markdown_digest)." {
            "date": str("Optional YYYY-MM-DD local calendar date (defaults to today; mutually exclusive with hours)."),
            "hours": int(1, 168, 24),
            "tz_offset_minutes": int(-720),
            "subscription_id": int(1),
            "artist_id": int(1),
            "include_items": bool(true),
            "max_posts": int(1, 500, 100),
        } [],
        mutate "propose_tag_items" => "Propose batch adding, removing, or replacing character tags on items. Enters the persistent human approval queue by default and returns an approval_id with impact preview." {
            "item_ids": iarr(1, MAX_BATCH_PROPOSAL_ITEMS),
            "tag_names": sarr,
            "mode": enum(["add", "remove", "set"], "add"),
        } ["item_ids", "tag_names"],
        mutate "propose_set_item_date" => "Propose batch updating or clearing manual recognized dates (YYYY-MM or YYYY-MM-DD) for items. Enters the approval queue by default." {
            "item_ids": iarr(1, MAX_BATCH_PROPOSAL_ITEMS),
            "manual_date": nstr("Normalized YYYY-MM or YYYY-MM-DD date string, or null to clear override."),
            "artist_id": int(1),
        } ["item_ids"],
        destroy "propose_recycle_items" => "Propose moving files/items to Gallery's dual-mode recycle bin. ALWAYS forced into the human approval queue and never deletes files automatically." {
            "item_ids": iarr(max MAX_RECYCLE_PROPOSAL_ITEMS),
            "paths": parr(MAX_RECYCLE_PROPOSAL_ITEMS),
        } [],
        mutate "propose_cluster_commit" => "Propose committing autonomous character cluster and noise decisions for an artist. Enters the approval queue by default." {
            "artist_id": int(1),
            "decisions": oarr,
            "noise_decisions": oarr,
            "after_item_id": int(0),
            "ignore_tags": sarr,
        } ["artist_id"],
        destroy "propose_archive_execute" => "Propose executing confirmed folder rename/archive plans on disk. ALWAYS forced into the human approval queue and never renames directories without explicit approval." {
            "artist_id": int(1),
            "plan_ids": iarr,
            "dry_run": bool(false),
            "all_artists": bool(false),
        } [],
    ]
}

fn tool_result(data: Value, is_error: bool, fallback: String) -> Value {
    let text = serde_json::to_string(&data).unwrap_or(fallback);
    json!({ "content": [{ "type": "text", "text": text }], "structuredContent": data, "isError": is_error })
}

fn tool_result_ok(data: Value) -> Value {
    tool_result(data, false, "{}".to_string())
}

fn tool_result_error(message: impl Into<String>, details: Option<Value>) -> Value {
    let msg = message.into();
    let mut payload = details.unwrap_or_else(|| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("error").or_insert_with(|| json!(msg));
    }
    tool_result(payload, true, msg)
}

async fn run_db<T, F>(state: &AppState, label: &str, f: F) -> RpcResult<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get()?;
        f(&conn)
    })
    .await
    .map_err(|e| rpc_err(JSONRPC_INTERNAL_ERROR, format!("{label} task failed: {e}")))?
    .map_err(|e| rpc_err(JSONRPC_INTERNAL_ERROR, e.to_string()))
}

type ReadTask = Box<dyn FnOnce(&Connection, &MediaRoots) -> Result<Value> + Send>;
type ProposalTask =
    Box<dyn FnOnce(&Connection, &MediaRoots, Option<String>) -> Result<ProposalBuild> + Send>;

enum ProposalBuild {
    Ready(String, Value, Value),
    ToolError(String, Option<Value>),
}

enum ToolPlan {
    Read(ReadTask),
    Propose(&'static str, ProposalTask),
}

async fn handle_tools_call(state: &AppState, params: Value) -> RpcResult {
    let obj = params.as_object().ok_or_else(|| {
        bad_params("tools/call params must be an object with 'name' and optional 'arguments'")
    })?;
    let tool_name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| bad_params("tools/call requires a non-empty string 'name'"))?;
    let raw_args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(bad_params("tools/call 'arguments' must be a JSON object")),
    };
    let args = Args(&raw_args);

    match plan_tool(tool_name, args)? {
        ToolPlan::Read(task) => {
            let roots = state.roots.clone();
            run_db(state, tool_name, move |conn| task(conn, &roots)).await
        }
        ToolPlan::Propose(action_type, build) => {
            run_proposal(state, action_type, args, build).await
        }
    }
}

#[derive(Clone, Copy)]
struct Args<'a>(&'a Map<String, Value>);

impl<'a> Args<'a> {
    fn opt<T>(
        self,
        key: &str,
        kind: &str,
        f: impl FnOnce(&Value) -> Option<T>,
    ) -> RpcResult<Option<T>> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => f(v)
                .map(Some)
                .ok_or_else(|| bad_params(format!("argument '{key}' must be {kind}"))),
        }
    }

    fn opt_str(self, key: &str) -> RpcResult<Option<String>> {
        self.opt(key, "a string", |v| v.as_str().map(str::to_string))
    }
    fn opt_bool(self, key: &str) -> RpcResult<Option<bool>> {
        self.opt(key, "a boolean", Value::as_bool)
    }
    fn opt_pos_i64(self, key: &str) -> RpcResult<Option<i64>> {
        self.opt(key, "a positive integer", |v| v.as_i64().filter(|&n| n > 0))
    }
    fn req_pos_i64(self, key: &str) -> RpcResult<i64> {
        self.opt_pos_i64(key)?
            .ok_or_else(|| bad_params(format!("missing required argument '{key}'")))
    }
    fn opt_non_neg_i64(self, key: &str) -> RpcResult<Option<i64>> {
        self.opt(key, "non-negative", |v| v.as_i64().filter(|&n| n >= 0))
    }
    fn limit(self, default: i64, max: i64) -> RpcResult<i64> {
        Ok(self.opt_pos_i64("limit")?.unwrap_or(default).min(max))
    }

    fn opt_enum(self, key: &str, allowed: &[&str]) -> RpcResult<Option<String>> {
        let val = self.opt_str(key)?;
        if let Some(ref s) = val {
            if !allowed.contains(&s.as_str()) {
                return Err(bad_params(format!(
                    "invalid {key} '{s}'; expected one of: {}",
                    allowed.join(", ")
                )));
            }
        }
        Ok(val)
    }

    fn opt_vec<T>(
        self,
        key: &str,
        max: usize,
        kind: &str,
        mut parse: impl FnMut(&Value) -> Option<Option<T>>,
    ) -> RpcResult<Option<Vec<T>>> {
        let Some(raw) = self.0.get(key).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let arr = raw
            .as_array()
            .ok_or_else(|| bad_params(format!("argument '{key}' must be an array of {kind}")))?;
        if arr.len() > max {
            return Err(bad_params(format!(
                "argument '{key}' exceeds maximum length of {max}"
            )));
        }
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let item = parse(v)
                .ok_or_else(|| bad_params(format!("every element of '{key}' must be {kind}")))?;
            out.extend(item);
        }
        Ok(Some(out))
    }

    fn opt_pos_i64_vec(self, key: &str, max: usize) -> RpcResult<Option<Vec<i64>>> {
        self.opt_vec(key, max, "a positive integer", |v| {
            v.as_i64().filter(|&n| n > 0).map(Some)
        })
    }

    fn opt_str_vec(self, key: &str, max: usize) -> RpcResult<Option<Vec<String>>> {
        self.opt_vec(key, max, "a string", |v| {
            v.as_str()
                .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_string()))
        })
    }

    fn opt_obj_vec(self, key: &str) -> RpcResult<Vec<Value>> {
        Ok(self
            .opt_vec(key, usize::MAX, "a JSON object", |v| {
                v.is_object().then(|| Some(v.clone()))
            })?
            .unwrap_or_default())
    }

    fn req_item_ids(self, max: usize) -> RpcResult<Vec<i64>> {
        let ids = dedup_preserve_order(
            self.opt_pos_i64_vec("item_ids", max)?
                .ok_or_else(|| bad_params("missing required argument 'item_ids'"))?,
        );
        if ids.is_empty() {
            return Err(bad_params("argument 'item_ids' must not be empty"));
        }
        Ok(ids)
    }
}

fn dedup_preserve_order(ids: Vec<i64>) -> Vec<i64> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

fn take_array(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn list_rename_plans(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: Option<i64>,
) -> Result<Vec<Value>> {
    Ok(take_array(
        &gallery_accel::list_folder_renames(conn, Some(roots), artist_id, false)?["plans"],
    ))
}

pub(crate) fn build_gallery_overview(conn: &Connection) -> Result<Value> {
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    let hash = gallery_accel::hash_status_response(conn).unwrap_or_else(|_| json!({}));
    let backlog = gallery_accel::character_organize::cluster_backlog_summary(conn, Some(10), &[])
        .unwrap_or_else(
            |_| json!({"artists": [], "total_artists": 0, "total_unorganized_items": 0}),
        );
    Ok(json!({
        "library": {
            "items_total": count("SELECT COUNT(*) FROM items WHERE missing = 0"),
            "images_total": count("SELECT COUNT(*) FROM items WHERE missing = 0 AND media_type = 'image'"),
            "videos_total": count("SELECT COUNT(*) FROM items WHERE missing = 0 AND media_type = 'video'"),
            "archives_total": count("SELECT COUNT(*) FROM items WHERE missing = 0 AND (media_type = 'archive' OR is_archive = 1)"),
            "missing_items_total": count("SELECT COUNT(*) FROM items WHERE missing != 0"),
            "artists_total": count("SELECT COUNT(*) FROM artists WHERE missing = 0"),
            "tags_total": count("SELECT COUNT(*) FROM tags"),
            "characters_total": count("SELECT COUNT(*) FROM characters"),
        },
        "hash": {
            "items": hash.get("items").cloned().unwrap_or_else(|| json!({})),
            "scan_candidates": hash.get("scan_candidates").cloned().unwrap_or_else(|| json!({})),
        },
        "unorganized": {
            "artists_with_backlog": backlog.get("total_artists").cloned().unwrap_or_else(|| json!(0)),
            "total_unorganized_items": backlog.get("total_unorganized_items").cloned().unwrap_or_else(|| json!(0)),
            "top_artists": backlog.get("artists").cloned().unwrap_or_else(|| json!([])),
        },
        "approvals": { "pending_count": pending_approvals_count(conn).unwrap_or(0) },
        "mcp_settings": load_mcp_settings(conn).unwrap_or_default(),
    }))
}

fn read_ok(f: impl FnOnce(&Connection, &MediaRoots) -> Result<Value> + Send + 'static) -> ToolPlan {
    ToolPlan::Read(Box::new(move |conn, roots| {
        Ok(tool_result_ok(f(conn, roots)?))
    }))
}

fn propose(
    action: &'static str,
    f: impl FnOnce(&Connection, &MediaRoots, Option<String>) -> Result<ProposalBuild> + Send + 'static,
) -> ToolPlan {
    ToolPlan::Propose(action, Box::new(f))
}

fn plan_tool(name: &str, args: Args<'_>) -> RpcResult<ToolPlan> {
    Ok(match name {
        "gallery_overview" => read_ok(|conn, _| build_gallery_overview(conn)),
        "list_artists" => {
            let q = args.opt_str("q")?;
            let limit = args.limit(50, 500)? as usize;
            let offset = args.opt_non_neg_i64("offset")?.unwrap_or(0) as usize;
            let include_missing = args.opt_bool("include_missing")?.unwrap_or(false);
            read_ok(move |conn, _| {
                let raw = gallery_accel::artists::artists_response(conn)?;
                let needle = q.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let needle_lc = needle.map(str::to_ascii_lowercase);
                let filtered: Vec<Value> = take_array(&raw)
                    .into_iter()
                    .filter(|row| {
                        (include_missing || row["missing"].as_i64().unwrap_or(0) == 0)
                            && needle.is_none_or(|query| {
                                let sf = |k| row[k].as_str().unwrap_or("");
                                gallery_accel::pinyin_search::text_matches_search(
                                    query,
                                    &[sf("name"), sf("path")],
                                ) || sf("search_text")
                                    .to_ascii_lowercase()
                                    .contains(needle_lc.as_deref().unwrap_or(""))
                            })
                    })
                    .collect();
                let total = filtered.len();
                let page: Vec<Value> = filtered.into_iter().skip(offset).take(limit).collect();
                Ok(json!({
                    "artists": page, "total": total, "limit": limit, "offset": offset,
                    "has_more": offset.saturating_add(page.len()) < total,
                }))
            })
        }
        "search_items" => plan_search_items(args)?,
        "get_item_detail" => {
            let id = args.req_pos_i64("item_id")?;
            ToolPlan::Read(Box::new(move |conn, _| {
                let data = gallery_accel::item_detail_response(conn, id)?;
                Ok(if data.get("item").is_none_or(Value::is_null) {
                    tool_result_error(
                        format!("item {id} not found"),
                        Some(json!({ "item_id": id })),
                    )
                } else {
                    tool_result_ok(data)
                })
            }))
        }
        "list_tags" => {
            let (artist_id, q, limit) = (
                args.opt_pos_i64("artist_id")?,
                args.opt_str("q")?,
                args.limit(100, 500)? as usize,
            );
            read_ok(move |conn, _| {
                let trimmed = q.as_deref().map(str::trim).filter(|s| !s.is_empty());
                if let (Some(aid), None) = (artist_id, trimmed) {
                    let rows = take_array(&gallery_accel::tags_response(conn, aid)?);
                    let total = rows.len();
                    let tags: Vec<Value> = rows.into_iter().take(limit).collect();
                    Ok(
                        json!({ "artist_id": aid, "tags": tags, "total": total, "truncated": total > limit }),
                    )
                } else {
                    let tags = take_array(
                        &gallery_accel::tag_search_response(conn, artist_id, trimmed, Some(limit))?
                            ["tags"],
                    );
                    Ok(json!({ "artist_id": artist_id, "total": tags.len(), "tags": tags }))
                }
            })
        }
        "cluster_backlog" => {
            let limit = Some(args.limit(50, 500)? as usize);
            let ignore = args.opt_str_vec("ignore_tags", 200)?.unwrap_or_default();
            read_ok(move |conn, _| {
                gallery_accel::character_organize::cluster_backlog_summary(conn, limit, &ignore)
            })
        }
        "archive_preview" => {
            let artist_id = args.opt_pos_i64("artist_id")?;
            let status_filter =
                args.opt_enum("status", &["draft", "confirmed", "done", "failed"])?;
            let limit = args.limit(100, 500)? as usize;
            read_ok(move |conn, roots| {
                let raw = list_rename_plans(conn, roots, artist_id)?;
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                for p in &raw {
                    *counts
                        .entry(p["status"].as_str().unwrap_or("unknown").into())
                        .or_default() += 1;
                }
                let filtered: Vec<Value> = raw
                    .into_iter()
                    .filter(|p| {
                        status_filter
                            .as_deref()
                            .is_none_or(|w| p["status"].as_str() == Some(w))
                    })
                    .collect();
                let total = filtered.len();
                let plans: Vec<Value> = filtered.into_iter().take(limit).collect();
                Ok(json!({
                    "artist_id": artist_id, "plans": plans, "total": total,
                    "truncated": total > plans.len(), "status_counts": counts,
                }))
            })
        }
        "pawchive_daily_summary" => {
            let date = args.opt_str("date")?;
            let hours = args.opt("hours", "an integer between 1 and 168", |v| {
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| (1..=168).contains(&n))
            })?;
            if date.as_deref().is_some_and(|s| !s.trim().is_empty()) && hours.is_some() {
                return Err(bad_params("date and hours are mutually exclusive"));
            }
            let tz_offset_minutes = args.opt(
                "tz_offset_minutes",
                "an integer between -720 and 840",
                |v| {
                    v.as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .filter(|&m| (-720..=840).contains(&m))
                },
            )?;
            let subscription_id = args.opt_pos_i64("subscription_id")?;
            let artist_id = args.opt_pos_i64("artist_id")?;
            let include_items = args.opt_bool("include_items")?;
            let max_posts = args.opt_pos_i64("max_posts")?.map(|n| n as usize);
            let query = gallery_accel::PawchiveDailySummaryQuery {
                date,
                hours,
                tz_offset_minutes,
                subscription_id,
                artist_id,
                include_items,
                max_posts,
            };
            read_ok(move |conn, _| gallery_accel::pawchive_daily_summary(conn, &query))
        }
        "propose_tag_items" => {
            let item_ids = args.req_item_ids(MAX_BATCH_PROPOSAL_ITEMS)?;
            let tag_names = args
                .opt_str_vec("tag_names", 200)?
                .ok_or_else(|| bad_params("missing required argument 'tag_names'"))?;
            let mode = args
                .opt_enum("mode", &["add", "remove", "set"])?
                .unwrap_or_else(|| "add".into());
            if tag_names.is_empty() && mode != "set" {
                return Err(bad_params(
                    "argument 'tag_names' must not be empty for add/remove mode",
                ));
            }
            propose(ACTION_TAG_ITEMS, move |conn, _, reason| {
                let (preview, affected, _) = preview_items_for_mutation(
                    conn,
                    &item_ids,
                    reason,
                    json!({ "mode": mode, "tag_names": tag_names }),
                )?;
                let verb = match mode.as_str() {
                    "remove" => "Remove",
                    "set" => "Set",
                    _ => "Add",
                };
                Ok(ProposalBuild::Ready(
                    format!(
                        "{verb} tags [{}] on {affected} item(s)",
                        tag_names.join(", ")
                    ),
                    json!({ "item_ids": item_ids, "tag_names": tag_names, "mode": mode }),
                    preview,
                ))
            })
        }
        "propose_set_item_date" => {
            let item_ids = args.req_item_ids(MAX_BATCH_PROPOSAL_ITEMS)?;
            let artist_id = args.opt_pos_i64("artist_id")?;
            let normalized_date = match args.opt_str("manual_date")?.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(raw) => Some(
                    gallery_accel::media_type::parse_manual_date_input(raw).ok_or_else(|| {
                        bad_params(format!(
                            "invalid manual_date '{raw}'; expected YYYY-MM or YYYY-MM-DD"
                        ))
                    })?,
                ),
            };
            propose(ACTION_SET_ITEM_DATE, move |conn, _, reason| {
                let (preview, affected, _) = preview_items_for_mutation(
                    conn,
                    &item_ids,
                    reason,
                    json!({ "artist_id": artist_id, "manual_date": normalized_date }),
                )?;
                let summary = match normalized_date.as_deref() {
                    Some(d) => format!("Set manual date '{d}' on {affected} item(s)"),
                    None => format!("Clear manual date override on {affected} item(s)"),
                };
                Ok(ProposalBuild::Ready(
                    summary,
                    json!({ "artist_id": artist_id, "item_ids": item_ids, "manual_date": normalized_date }),
                    preview,
                ))
            })
        }
        "propose_recycle_items" => {
            let item_ids = dedup_preserve_order(
                args.opt_pos_i64_vec("item_ids", MAX_RECYCLE_PROPOSAL_ITEMS)?
                    .unwrap_or_default(),
            );
            let paths = args
                .opt_str_vec("paths", MAX_RECYCLE_PROPOSAL_ITEMS)?
                .unwrap_or_default();
            let total_req = item_ids.len() + paths.len();
            if total_req == 0 {
                return Err(bad_params(
                    "propose_recycle_items requires non-empty 'item_ids' or 'paths'",
                ));
            }
            if total_req > MAX_RECYCLE_PROPOSAL_ITEMS {
                return Err(bad_params(format!(
                    "propose_recycle_items exceeds maximum of {MAX_RECYCLE_PROPOSAL_ITEMS} items"
                )));
            }
            propose(ACTION_RECYCLE_ITEMS, move |conn, _, reason| {
                let recycle_target = gallery_accel::recycle::get_recycle_target_setting(conn);
                let (mut preview, affected, bytes) = preview_items_for_mutation(
                    conn,
                    &item_ids,
                    reason,
                    json!({
                        "requested_paths": paths, "requested_paths_count": paths.len(),
                        "recycle_target": recycle_target,
                    }),
                )?;
                let targets = affected + paths.len() as u64;
                preview["total_targets"] = json!(targets);
                Ok(ProposalBuild::Ready(
                    format!("Move {targets} item(s) ({bytes} bytes) to recycle bin"),
                    json!({ "item_ids": item_ids, "paths": paths }),
                    preview,
                ))
            })
        }
        "propose_cluster_commit" => plan_propose_cluster_commit(args)?,
        "propose_archive_execute" => plan_propose_archive_execute(args)?,
        other => return Err(bad_params(format!("unknown tool: '{other}'"))),
    })
}

fn plan_search_items(args: Args<'_>) -> RpcResult<ToolPlan> {
    let artist_id = args.opt_pos_i64("artist_id")?;
    let media_type = args.opt_enum(
        "media_type",
        &["image", "video", "archive", "source", "text"],
    )?;
    let tags_csv = match args.0.get("tags") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Some(Value::Array(_)) => args
            .opt_str_vec("tags", usize::MAX)?
            .filter(|v| !v.is_empty())
            .map(|v| v.join(",")),
        Some(_) => {
            return Err(bad_params(
                "argument 'tags' must be an array of strings or comma-separated string",
            ))
        }
    };
    let (q, sort) = (args.opt_str("q")?, args.opt_str("sort")?);
    let (untagged, favorite_only, duplicates_only) = (
        args.opt_bool("untagged")?,
        args.opt_bool("favorite_only")?,
        args.opt_bool("duplicates_only")?,
    );
    let limit = args.limit(50, gallery_accel::MAX_ITEM_PAGE_LIMIT)?;
    let offset = args.opt_non_neg_i64("offset")?.unwrap_or(0);
    Ok(read_ok(move |conn, _| {
        gallery_accel::items_page_query_response_with_undated(
            conn,
            artist_id,
            Some(limit),
            Some(offset),
            sort.as_deref(),
            media_type.as_deref(),
            None,
            None,
            None,
            None,
            untagged,
            None,
            duplicates_only,
            tags_csv.as_deref(),
            q.as_deref(),
            false,
            favorite_only,
            None,
            None,
        )
    }))
}

fn plan_propose_cluster_commit(args: Args<'_>) -> RpcResult<ToolPlan> {
    let artist_id = args.req_pos_i64("artist_id")?;
    let (decisions, noise_decisions) = (
        args.opt_obj_vec("decisions")?,
        args.opt_obj_vec("noise_decisions")?,
    );
    if decisions.is_empty() && noise_decisions.is_empty() {
        return Err(bad_params(
            "propose_cluster_commit requires non-empty 'decisions' or 'noise_decisions'",
        ));
    }
    let after_item_id = args.opt_non_neg_i64("after_item_id")?;
    let ignore_tags = args.opt_str_vec("ignore_tags", 200)?.unwrap_or_default();

    Ok(propose(ACTION_CLUSTER_COMMIT, move |conn, _, reason| {
        let Some(artist_name) = conn
            .query_row(
                "SELECT name FROM artists WHERE id = ?1",
                params![artist_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(ProposalBuild::ToolError(
                format!("artist {artist_id} not found"),
                Some(json!({ "artist_id": artist_id })),
            ));
        };

        let mut verdict_counts: BTreeMap<String, usize> = BTreeMap::new();
        let (mut characters, mut seen, mut total_items) = (Vec::new(), HashSet::new(), 0usize);
        for (entry, items) in decisions
            .iter()
            .map(|d| (d, d["item_ids"].as_array().map_or(0, Vec::len)))
            .chain(noise_decisions.iter().map(|nd| (nd, 1)))
        {
            *verdict_counts
                .entry(entry["verdict"].as_str().unwrap_or("UNKNOWN").into())
                .or_default() += 1;
            total_items += items;
            if let Some(chars) = entry["characters"].as_array() {
                for name in chars.iter().filter_map(|c| c["name"].as_str()) {
                    if seen.insert(name.to_string()) {
                        characters.push(name.to_string());
                    }
                }
            }
        }
        Ok(ProposalBuild::Ready(
            format!(
                "Commit {} cluster + {} noise decision(s) (~{total_items} items) for artist '{artist_name}'",
                decisions.len(),
                noise_decisions.len(),
            ),
            json!({
                "artist_id": artist_id, "decisions": decisions, "noise_decisions": noise_decisions,
                "after_item_id": after_item_id, "ignore_tags": ignore_tags,
            }),
            json!({
                "artist_id": artist_id, "artist_name": artist_name,
                "cluster_decision_count": decisions.len(), "noise_decision_count": noise_decisions.len(),
                "targeted_item_count": total_items, "verdict_counts": verdict_counts,
                "characters": characters, "reason": reason,
            }),
        ))
    }))
}

fn plan_propose_archive_execute(args: Args<'_>) -> RpcResult<ToolPlan> {
    let artist_id = args.opt_pos_i64("artist_id")?;
    let plan_ids = args
        .opt_pos_i64_vec("plan_ids", 500)?
        .map(dedup_preserve_order);
    let dry_run = args.opt_bool("dry_run")?.unwrap_or(false);
    let all_artists = args.opt_bool("all_artists")?.unwrap_or(false);
    if artist_id.is_none() && !all_artists {
        return Err(bad_params(
            "propose_archive_execute requires 'artist_id' or 'all_artists': true",
        ));
    }
    Ok(propose(
        ACTION_ARCHIVE_EXECUTE,
        move |conn, roots, reason| {
            let id_filter: Option<HashSet<i64>> =
                plan_ids.as_ref().map(|ids| ids.iter().copied().collect());
            let confirmed: Vec<Value> = list_rename_plans(conn, roots, artist_id)?
                .into_iter()
                .filter(|p| {
                    p["status"].as_str() == Some("confirmed")
                        && id_filter
                            .as_ref()
                            .is_none_or(|s| s.contains(&p["id"].as_i64().unwrap_or(0)))
                })
                .collect();
            let total_files = confirmed.iter().fold(0i64, |acc, p| {
                acc.saturating_add(p["file_count"].as_i64().unwrap_or(0))
            });
            let samples: Vec<Value> = confirmed
                .iter()
                .take(15)
                .map(|p| {
                    json!({
                        "id": p["id"].as_i64().unwrap_or(0), "artist_id": p["artist_id"],
                        "source_folder": p["source_folder"], "target_folder": p["target_folder"],
                        "file_count": p["file_count"].as_i64().unwrap_or(0), "status": "confirmed",
                    })
                })
                .collect();
            let scope = if all_artists {
                "all artists".into()
            } else {
                format!("artist #{}", artist_id.unwrap_or(0))
            };
            let suffix = if dry_run { " (dry run)" } else { "" };
            Ok(ProposalBuild::Ready(
                format!(
                    "Execute {} confirmed folder archive plan(s) for {scope}{suffix}",
                    confirmed.len()
                ),
                json!({
                    "artist_id": artist_id, "plan_ids": plan_ids, "dry_run": dry_run, "all_artists": all_artists,
                }),
                json!({
                    "artist_id": artist_id, "all_artists": all_artists, "dry_run": dry_run,
                    "confirmed_plan_count": confirmed.len(), "total_files": total_files,
                    "sample_plans": samples, "reason": reason,
                }),
            ))
        },
    ))
}

async fn run_proposal(
    state: &AppState,
    action_type: &'static str,
    args: Args<'_>,
    build: ProposalTask,
) -> RpcResult {
    let reason = args.opt_str("reason")?;
    let requested_by = args
        .opt_str("requested_by")?
        .unwrap_or_else(|| "mcp-agent".into());
    if !(state.capabilities.writes && !state.capabilities.read_only) {
        return Ok(tool_result_error(
            "write capability is disabled; cannot enqueue or execute write proposals in read-only mode",
            Some(json!({ "action_type": action_type })),
        ));
    }

    let enforced = is_enforced_approval_action(action_type);
    let (pool, roots, scan, bus) = (
        Arc::clone(&state.pool),
        state.roots.clone(),
        Arc::clone(&state.scan),
        state.event_bus.clone(),
    );
    let outcome = tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = pool.get()?;
        let (summary, payload, preview) = match build(&conn, &roots, reason)? {
            ProposalBuild::Ready(s, p, v) => (s, p, v),
            ProposalBuild::ToolError(msg, details) => return Ok(tool_result_error(msg, details)),
        };
        let settings = load_mcp_settings(&conn)?;
        // ENFORCED_APPROVAL_ACTIONS (recycle_items, archive_execute) always queue.
        if enforced || settings.requires_approval(action_type) {
            let rec = enqueue_approval_with_roots(
                &conn,
                Some(&roots),
                action_type,
                &summary,
                &payload,
                &preview,
                &requested_by,
            )?;
            bus.publish_task(json!({
                "kind": "mcp_approval", "approval_id": rec.id, "action_type": rec.action_type,
                "status": rec.status, "summary": rec.summary,
            }));
            bus.publish_notification(json!({
                "event": "mcp_approval_pending", "approval_id": rec.id, "action_type": rec.action_type,
                "summary": rec.summary, "requested_by": rec.requested_by,
            }));
            return Ok(tool_result_ok(json!({
                "status": "pending_approval", "approval_required": true, "enforced_approval": enforced,
                "approval_id": rec.id, "action_type": rec.action_type, "summary": rec.summary,
                "preview": rec.preview, "requested_by": rec.requested_by, "created_at": rec.created_at,
                "precondition_digest": rec.precondition_digest,
                "approve_endpoint": format!("/api/mcp/approvals/{}/approve", rec.id),
                "reject_endpoint": format!("/api/mcp/approvals/{}/reject", rec.id),
            })));
        }

        let result = execute_action_payload(&conn, &roots, &scan, action_type, &payload)?;
        bus.publish_task(json!({
            "kind": "mcp_direct_action", "action_type": action_type, "status": "executed", "summary": summary,
        }));
        Ok(tool_result_ok(json!({
            "status": "executed", "approval_required": false, "enforced_approval": false,
            "action_type": action_type, "summary": summary, "preview": preview, "result": result,
        })))
    })
    .await
    .map_err(|e| rpc_err(JSONRPC_INTERNAL_ERROR, format!("proposal task failed: {e}")))?;

    Ok(outcome.unwrap_or_else(|err| {
        tool_result_error(err.to_string(), Some(json!({ "action_type": action_type })))
    }))
}

fn preview_items_for_mutation(
    conn: &Connection,
    item_ids: &[i64],
    reason: Option<String>,
    extra: Value,
) -> Result<(Value, u64, i64)> {
    let (mut found_count, mut total_bytes) = (0u64, 0i64);
    let (mut artists, mut missing_ids, mut samples) = (HashSet::new(), Vec::new(), Vec::new());

    if !item_ids.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT id, artist_id, file_name, file_path, COALESCE(file_size, 0),
                    COALESCE(NULLIF(manual_date, ''), NULLIF(detected_date, ''), date, '')
             FROM items WHERE id = ?1 AND missing = 0",
        )?;
        for &id in item_ids {
            let need_sample = samples.len() < 10;
            let row = stmt
                .query_row([id], |r| {
                    let (aid, size): (i64, i64) = (r.get(1)?, r.get(4)?);
                    let sample = if need_sample {
                        Some(json!({
                            "id": r.get::<_, i64>(0)?, "artist_id": aid,
                            "file_name": r.get::<_, String>(2)?, "file_path": r.get::<_, String>(3)?,
                            "file_size": size, "display_date": r.get::<_, String>(5)?,
                        }))
                    } else {
                        None
                    };
                    Ok((aid, size, sample))
                })
                .optional()?;
            match row {
                Some((aid, size, sample)) => {
                    found_count += 1;
                    total_bytes = total_bytes.saturating_add(size.max(0));
                    artists.insert(aid);
                    samples.extend(sample);
                }
                None if missing_ids.len() < 50 => missing_ids.push(id),
                None => {}
            }
        }
    }

    let mut base = json!({
        "requested_item_count": item_ids.len(), "affected_item_count": found_count,
        "artist_count": artists.len(), "total_bytes": total_bytes,
        "missing_item_ids": missing_ids, "sample_items": samples, "reason": reason,
    });
    extend_json_object(&mut base, extra);
    Ok((base, found_count, total_bytes))
}

//! HTTP routes for the native Streamable HTTP MCP endpoint (`/mcp`) and
//! human approval queue management (`/api/mcp/*`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::Event as SseEvent;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent_approvals::{
    approve_and_execute_action, list_approvals, load_mcp_settings, mcp_settings_value,
    merge_mcp_settings_update, reject_action, save_mcp_settings, STATUS_EXECUTED,
};
use crate::mcp_server::{
    handle_mcp_raw_body, jsonrpc_error, session_store, McpHttpOutcome, MCP_PROTOCOL_VERSION_LATEST,
    MCP_SERVER_DISABLED_ERROR, RESOURCE_APPROVALS_PENDING_URI,
};
use crate::route_kit::{
    bus_sse_response, db_get, db_get_q, header_trimmed, mgmt_put_j, ApiError, ApiResponse,
    ApiResult,
};
use crate::routes::AppState;
use gallery_accel::route_params::StatusPageQuery;

const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";
const MAX_MCP_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Exported Axum sub-router providing `/mcp` and `/api/mcp/*`.
pub fn mcp_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/mcp",
            post(api_mcp_post).get(api_mcp_get).delete(api_mcp_delete),
        )
        .route(
            "/api/mcp/settings",
            db_get(|c| Ok::<_, anyhow::Error>(mcp_settings_value(&load_mcp_settings(c)?))).merge(
                mgmt_put_j(|c, patch: Value| -> ApiResult<_> {
                    let updated = merge_mcp_settings_update(&load_mcp_settings(c)?, &patch)
                        .map_err(ApiError::bad_request)?;
                    save_mcp_settings(c, &updated)?;
                    Ok(mcp_settings_value(&updated))
                }),
            ),
        )
        .route(
            "/api/mcp/approvals",
            db_get_q(|c, q: StatusPageQuery| {
                list_approvals(c, q.status.as_deref(), q.limit, q.offset)
            }),
        )
        .route(
            "/api/mcp/approvals/{id}/approve",
            post(api_mcp_approval_approve),
        )
        .route(
            "/api/mcp/approvals/{id}/reject",
            post(api_mcp_approval_reject),
        )
}

fn check_mcp_transport_auth(state: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    state.require_management_with_policy(headers, false, true, "cross-site MCP request is refused")
}

fn extract_session_id(headers: &HeaderMap) -> Option<String> {
    header_trimmed(headers, MCP_SESSION_ID_HEADER).map(str::to_string)
}

fn attach_session_header(resp: &mut Response, session_id: Option<&str>) {
    if let Some(sid) = session_id {
        if let Ok(val) = HeaderValue::from_str(sid) {
            resp.headers_mut()
                .insert(HeaderName::from_static(MCP_SESSION_ID_HEADER), val);
        }
    }
}

/// Common preflight for `POST /mcp` and `GET /mcp`: verify transport auth,
/// check enabled setting, and reject terminated sessions.
async fn prepare_mcp_transport(state: &AppState, headers: &HeaderMap) -> ApiResult<Option<String>> {
    check_mcp_transport_auth(state, headers)?;
    let enabled = state
        .spawn_blocking_read(|conn| Ok(load_mcp_settings(conn)?.enabled))
        .await?;
    if !enabled {
        return Err(ApiError::json(
            StatusCode::SERVICE_UNAVAILABLE,
            jsonrpc_error(
                Value::Null,
                MCP_SERVER_DISABLED_ERROR,
                "MCP server is disabled in settings",
            ),
        ));
    }
    let sid = extract_session_id(headers);
    if sid
        .as_deref()
        .is_some_and(|s| session_store().is_terminated(s))
    {
        return Err(ApiError::not_found("MCP session has been terminated"));
    }
    Ok(sid)
}

/// `POST /mcp` — Streamable HTTP JSON-RPC 2.0 entry point (single or batch).
async fn api_mcp_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResponse {
    check_mcp_transport_auth(&state, &headers)?;
    if body.len() > MAX_MCP_BODY_BYTES {
        return Err(ApiError::json(
            StatusCode::PAYLOAD_TOO_LARGE,
            jsonrpc_error(
                Value::Null,
                crate::mcp_server::JSONRPC_INVALID_REQUEST,
                "request payload exceeds 2 MiB limit",
            ),
        ));
    }
    let incoming_sid = prepare_mcp_transport(&state, &headers).await?;
    let (mut resp, session_id) =
        match handle_mcp_raw_body(&state, incoming_sid.as_deref(), &body).await {
            McpHttpOutcome::Accepted { session_id } => {
                (StatusCode::ACCEPTED.into_response(), session_id)
            }
            McpHttpOutcome::Json {
                status_bad_request,
                body: payload,
                session_id,
            } => (
                (
                    if status_bad_request {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::OK
                    },
                    Json(payload),
                )
                    .into_response(),
                session_id,
            ),
        };
    attach_session_header(&mut resp, session_id.as_deref());
    Ok(resp)
}

/// `GET /mcp` — Streamable HTTP SSE channel when `Accept: text/event-stream`
/// is requested, or `405 Method Not Allowed` with Streamable HTTP capability hints.
async fn api_mcp_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResponse {
    let incoming_sid = prepare_mcp_transport(&state, &headers).await?;
    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.to_ascii_lowercase().contains("text/event-stream"));
    if !wants_sse {
        let mut resp = (
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({
                "error": "GET /mcp requires Accept: text/event-stream; send JSON-RPC requests via POST /mcp",
                "protocol": "mcp",
                "protocolVersion": MCP_PROTOCOL_VERSION_LATEST,
                "transport": "streamable-http",
                "methods": ["POST", "DELETE"],
            })),
        )
            .into_response();
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
        return Ok(resp);
    }

    let rx = state.event_bus.subscribe();
    let first = SseEvent::default().comment("mcp-stream-ready");
    let mut response = bus_sse_response(state.event_bus.clone(), rx, first, |ev| {
        let is_mcp = ev.payload.get("kind").and_then(Value::as_str) == Some("mcp_approval")
            || ev
                .payload
                .get("event")
                .and_then(Value::as_str)
                .is_some_and(|e| e.starts_with("mcp_approval"));
        if !is_mcp {
            return None;
        }
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "uri": RESOURCE_APPROVALS_PENDING_URI }
        });
        Some(
            SseEvent::default()
                .event("message")
                .id(ev.id.to_string())
                .data(notification.to_string()),
        )
    });
    attach_session_header(&mut response, incoming_sid.as_deref());
    Ok(response)
}

/// `DELETE /mcp` — Close an MCP Streamable HTTP session and return `204 No Content`.
async fn api_mcp_delete(State(state): State<AppState>, headers: HeaderMap) -> ApiResponse {
    check_mcp_transport_auth(&state, &headers)?;
    if let Some(sid) = extract_session_id(&headers) {
        session_store().terminate_session(&sid);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn api_mcp_approval_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> ApiResult {
    state.require_management(&headers, false)?;
    let record = approve_and_execute_action(&state, id).await?;
    Ok(Json(json!({
        "ok": record.status == STATUS_EXECUTED,
        "status": record.status,
        "result": record.result,
        "error": record.error_message,
        "approval": record,
    })))
}

#[derive(Debug, Default, Deserialize)]
struct RejectApprovalBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn api_mcp_approval_reject(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Option<Json<RejectApprovalBody>>,
) -> ApiResult {
    state.require_management(&headers, true)?;
    let reason = body.and_then(|Json(b)| b.reason);
    let record = state
        .spawn_blocking_read(move |conn| Ok(reject_action(conn, id, reason.as_deref())?))
        .await?;

    state.event_bus.publish_task(json!({
        "kind": "mcp_approval",
        "approval_id": record.id,
        "action_type": record.action_type,
        "status": record.status,
        "summary": record.summary,
    }));
    state.event_bus.publish_notification(json!({
        "event": "mcp_approval_rejected",
        "approval_id": record.id,
        "action_type": record.action_type,
        "status": record.status,
        "summary": record.summary,
        "reason": record.error_message,
    }));
    Ok(Json(json!({
        "ok": true,
        "status": record.status,
        "approval": record,
    })))
}

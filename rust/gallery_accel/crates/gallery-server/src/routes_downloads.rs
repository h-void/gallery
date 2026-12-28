//! HTTP handlers for Pawchive subscriptions, acquisition, content groups, and Netdisk bridge routes.

use std::path::{Path as FsPath, PathBuf};

use axum::extract::ConnectInfo;
use axum::http::header;
use axum::routing::{get, post};
use axum::Router;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;

use crate::route_kit::{
    db_del_p, db_get, db_get_p, db_get_pq, db_get_q, db_post, db_post_j, db_post_j_roots,
    db_post_p, db_post_pj, db_post_read_j, db_put_j, open_ml_conn, ApiError, ApiResult,
};
use gallery_accel::route_params::LimitQuery;
use gallery_accel::{
    accept_legacy_scope, add_subscription_from_url_with_parent, apply_grouping,
    apply_naming_migration, assess_post, assess_work_from_ledger, bridge_move_is_isolated,
    bridge_script_revision, cancel_attempt, content_group_locations, content_group_members,
    content_groups_for_day, create_adhoc_bridge_task, create_attempt, create_bridge_task,
    default_bridge_identity, delete_subscription, demand_set, ensure_content_group_schema,
    finish_pawchive_sync, generate_event_scripter_loader, generate_event_scripter_script,
    get_pawchive_settings, get_subscription, group_index_entries, latest_bridge_session,
    list_artist_posts_page, list_bridge_tasks, list_content_groups, list_filtered_post_ids,
    list_pawchive_events, list_post_attempts, list_post_candidates, list_subscription_posts,
    list_subscriptions, list_work_group_links, load_bridge_task, load_netdisk_settings,
    mark_group_location_manual, netdisk_is_disconnected, normalize_loopback_base_url,
    path_under_authorized_roots, pawchive_daily_summary, pawchive_http_client,
    pawchive_sync_status, plan_manual_post, plan_naming_migration, post_evidence_state,
    preview_day_pairing, process_bridge_exchange, queue_bridge_command, record_external_receipt,
    record_post_decision, record_selection, remember_bridge_token, remove_bridge_task,
    resolve_netdisk_staging_directory, rotate_bridge_token, run_manual_attempt,
    run_pawchive_reconcile, run_pawchive_sync, save_netdisk_settings, save_pawchive_settings,
    saved_bridge_token, set_netdisk_disconnected, set_subscription_mode,
    signed_bridge_script_bundle, submit_bridge_task, subscription_summary, toggle_subscription,
    try_begin_pawchive_sync, verify_bridge_token, verify_post_files, BridgeCapabilities,
    BridgeExchangePayload, BridgeTask, CancelOutcome, DatePrecision, DecisionOutcome,
    ExternalReceipt, LegacyScopeOutcome, MediaRoots, NamingApplyRequest, NetdiskSettings,
    PawchiveDailySummaryQuery, PawchiveSettings, PostDecisionAction, PostListFilter,
    ReceiptOutcome, SubscriptionMode, SyncTrigger, WorkNamingContext, BRIDGE_TASK_REGISTERED,
    BRIDGE_TASK_REMOVED, BRIDGE_TASK_SETTLED, BRIDGE_TASK_SUBMITTED, LEDGER_REASON_UNKNOWN_WORK,
    MAX_ITEM_PAGE_LIMIT, MAX_PAGINATION_LIMIT, NETDISK_BRIDGE_PAYLOAD_MAX_BYTES,
    NETDISK_LOADER_VERSION, NETDISK_PROTOCOL_VERSION, NETDISK_SCRIPT_VERSION,
    PAWCHIVE_FILTER_SELECTION_MAX_POSTS,
};

use super::*;

const NETDISK_BRIDGE_SCRIPT_BODY_MAX_BYTES: usize = 16 * 1024;

pub(super) fn routes() -> Router<AppState> {
    let settings_mr = || {
        db_get(|c| -> ApiResult<Value> {
            Ok(json!({"settings": get_pawchive_settings(c)?, "defaults": PawchiveSettings::default()}))
        })
        .merge(db_put_j(|c, payload: PawchiveSettings| -> ApiResult<Value> {
            save_pawchive_settings(c, &payload)?;
            Ok(json!({"settings": payload}))
        }))
    };
    let subs_mr = || {
        db_get(|c| -> ApiResult<Value> { Ok(json!({"subscriptions": list_subscriptions(c)?})) })
            .merge(db_post_j_roots(add_pawchive_subscription))
    };
    let del_sub_mr = || {
        db_del_p(|c, id| -> ApiResult<Value> {
            if !delete_subscription(c, id)? {
                return Err(ApiError::not_found("subscription not found"));
            }
            Ok(json!({"deleted": id}))
        })
    };
    let sub_posts_mr = || {
        db_get_pq(|c, id, q: PawchivePostsQuery| -> ApiResult<Value> {
            let page = list_subscription_posts(c, id, q.day.as_deref(), q.cursor, q.limit)?;
            Ok(json!({"posts": page.posts, "total": page.total, "next_cursor": page.next_cursor}))
        })
    };
    let acq_mr = || db_get_p(pawchive_post_acquisition);
    let post_list_mr = || {
        db_get_q(|c, q: StablePostsQuery| -> ApiResult<Value> {
            let filter = PostListFilter {
                day: q.day,
                state: q.state,
                search: q.search,
                artist_id: q.artist_id,
            };
            let page =
                list_artist_posts_page(c, q.subscription_id, q.cursor.as_deref(), q.limit, filter)
                    .map_err(|e| {
                        let msg = e.to_string();
                        if msg.contains("cursor") {
                            ApiError::bad_request(msg)
                        } else {
                            ApiError::from(e)
                        }
                    })?;
            Ok(json!({
                "posts": page.posts,
                "total": page.total,
                "next_cursor": page.next_cursor,
                "snapshot_revision": page.snapshot_revision,
                "truncated": page.truncated,
            }))
        })
    };
    let cancel_attempt_mr = || {
        db_post_p(|c, attempt_id: String| -> ApiResult<Value> {
            match cancel_attempt(c, &attempt_id)? {
                CancelOutcome::Cancelled { posts } => Ok(json!({
                    "attempt_id": attempt_id, "state": "cancelled", "outstanding_posts": posts
                })),
                CancelOutcome::AlreadyCancelled => Ok(json!({
                    "attempt_id": attempt_id, "state": "cancelled", "outstanding_posts": 0
                })),
                CancelOutcome::AlreadyFinished => Err(ApiError::json(
                    StatusCode::CONFLICT,
                    json!({"error": "attempt already finished", "attempt_id": attempt_id, "state": "done"}),
                )),
                CancelOutcome::Unknown => Err(ApiError::json(
                    StatusCode::NOT_FOUND,
                    json!({"error": "unknown attempt", "attempt_id": attempt_id}),
                )),
            }
        })
    };

    let sync_route = |trigger, reconcile| {
        post(move |State(s): State<AppState>| async move {
            launch_pawchive_round(&s, trigger, None, reconcile).await
        })
    };
    let sync_sub_route = |reconcile| {
        post(
            move |State(s): State<AppState>, Path(id): Path<i64>| async move {
                launch_pawchive_round(&s, SyncTrigger::Check, Some(id), reconcile).await
            },
        )
    };

    Router::new()
        .route("/api/pawchive/settings", settings_mr())
        .route("/api/pawchive/subscriptions", subs_mr())
        .route("/api/pawchive/subscriptions/{id}", del_sub_mr())
        .route(
            "/api/pawchive/subscriptions/{id}/toggle",
            db_post_pj(|c, id, b: PawchiveToggleBody| -> ApiResult<Value> {
                if !toggle_subscription(c, id, b.enabled)? {
                    return Err(ApiError::not_found("subscription not found"));
                }
                Ok(json!({"id": id, "enabled": b.enabled}))
            }),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/mode",
            db_post_pj(|c, id, b: PawchiveModeBody| -> ApiResult<Value> {
                let mode = SubscriptionMode::parse(b.mode.as_deref().unwrap_or("manual"));
                if !set_subscription_mode(c, id, mode)? {
                    return Err(ApiError::not_found("subscription not found"));
                }
                Ok(json!({"id": id, "mode": mode.as_str()}))
            }),
        )
        .route("/api/pawchive/status", get(|| async { Json(json!({"status": pawchive_sync_status()})) }))
        .route(
            "/api/pawchive/events",
            db_get_q(|c, q: LimitQuery| -> ApiResult<Value> {
                Ok(json!({"events": list_pawchive_events(c, q.limit.map(|v| v.clamp(1, 10_000)))?}))
            }),
        )
        .route(
            "/api/pawchive/daily-summary",
            db_get_q(|c, q: PawchiveDailySummaryQueryParams| -> ApiResult<Value> {
                Ok(pawchive_daily_summary(c, &q.into())?)
            }),
        )
        .route("/api/pawchive/sync", sync_route(SyncTrigger::Manual, false))
        .route("/api/pawchive/check", sync_route(SyncTrigger::Check, false))
        .route(
            "/api/pawchive/reconcile",
            sync_route(SyncTrigger::Check, true),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/check",
            sync_sub_route(false),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/reconcile",
            sync_sub_route(true),
        )
        .route(
            "/api/pawchive/audit-evidence",
            db_get_q(|c, q: AuditEvidenceQuery| {
                gallery_accel::evidence_audit::audit_evidence_bindings(
                    c,
                    q.limit.unwrap_or(MAX_PAGINATION_LIMIT as usize),
                )
            }),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/summary",
            db_get_p(|c, id| -> ApiResult<Value> {
                let summary = subscription_summary(c, id).map_err(|e| {
                    let msg = e.to_string();
                    if msg.contains("Query returned no rows") {
                        ApiError::not_found("subscription not found")
                    } else {
                        ApiError::from(anyhow::anyhow!(msg))
                    }
                })?;
                Ok(json!({"summary": summary}))
            }),
        )
        .route("/api/pawchive/subscriptions/{id}/posts", sub_posts_mr())
        .route(
            "/api/pawchive/posts/{id}/decisions",
            db_post_pj(pawchive_post_decision),
        )
        .route(
            "/api/pawchive/posts/{id}/accept-legacy-scope",
            db_post_pj(|c, id, b: AcceptanceBody| -> ApiResult<Value> {
                match accept_legacy_scope(
                    c,
                    id,
                    b.reason.as_deref().unwrap_or(""),
                    b.bound_path.as_deref().unwrap_or(""),
                )? {
                    LegacyScopeOutcome::Accepted { covered } => Ok(json!({
                        "accepted": true, "post_id": id, "covered_resource_versions": covered
                    })),
                    LegacyScopeOutcome::Covered => Ok(json!({
                        "accepted": false,
                        "post_id": id,
                        "reason": "this work already carries an exact accepted scope",
                    })),
                    LegacyScopeOutcome::NotFound => Err(ApiError::not_found("post not found")),
                }
            }),
        )
        .route("/api/pawchive/posts/{id}/acquisition", acq_mr())
        .route(
            "/api/pawchive/posts/{id}/candidates",
            db_get_pq(|c, id, q: LimitQuery| -> ApiResult<Value> {
                Ok(json!({"candidates": list_post_candidates(c, id, q.limit)?}))
            }),
        )
        .route(
            "/api/pawchive/posts/{id}/attempts",
            db_get_p(|c, id| -> ApiResult<Value> {
                Ok(json!({"attempts": list_post_attempts(c, id)?}))
            }),
        )
        .route(
            "/api/pawchive/selections/preview",
            db_post_read_j(pawchive_selection_preview),
        )
        .route(
            "/api/pawchive/selections",
            db_post_j(pawchive_create_selection),
        )
        .route("/api/pawchive/attempts", post(api_pawchive_create_attempt))
        .route("/api/pawchive/attempts/{attempt_id}/cancel", cancel_attempt_mr())
        .route(
            "/api/pawchive/posts/{id}/verify",
            db_post_p(|c, id| -> ApiResult<Value> {
                Ok(json!({"report": verify_post_files(c, id)?}))
            }),
        )
        .route(
            "/api/pawchive/posts/{id}/files",
            db_get_p(pawchive_list_post_files),
        )
        .route(
            "/api/pawchive/posts/{id}/files/{file_id}/retry",
            post(api_pawchive_file_retry),
        )
        .route(
            "/api/pawchive/posts/{id}/import",
            post(api_pawchive_post_import),
        )
        .route("/api/pawchive/posts", post_list_mr())
        .route(
            "/api/pawchive/groups",
            db_get_q(|c, q: ContentGroupsQuery| -> ApiResult<Value> {
                if let Some(day) = q.day.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                    let groups = content_groups_for_day(c, q.scope.as_deref().unwrap_or(""), day)?;
                    return Ok(json!({"day": day, "groups": groups}));
                }
                let groups =
                    list_content_groups(c, q.scope.as_deref(), q.include_gone.unwrap_or(false))?;
                Ok(json!({"groups": groups}))
            }),
        )
        .route(
            "/api/pawchive/groups/{group_id}",
            db_get_p(|c, group_id: String| -> ApiResult<Value> {
                Ok(json!({
                    "group_id": group_id,
                    "members": content_group_members(c, &group_id)?,
                    "locations": content_group_locations(c, &group_id)?,
                }))
            }),
        )
        .route(
            "/api/pawchive/groups/{group_id}/locations",
            db_post_pj(|c, group_id: String, b: GroupLocationBody| -> ApiResult<Value> {
                let changed = mark_group_location_manual(
                    c,
                    &group_id,
                    &b.relative_path,
                    b.manual.unwrap_or(true),
                    b.source_operation.as_deref().unwrap_or("user"),
                )?;
                Ok(json!({"group_id": group_id, "relative_path": b.relative_path, "changed": changed}))
            }),
        )
        .route(
            "/api/pawchive/pairing/preview",
            db_get_q(|c, q: PairingQuery| -> ApiResult<Value> {
                let r = preview_day_pairing(
                    c,
                    q.scope.as_deref(),
                    &q.day,
                    q.range_incomplete.unwrap_or(false),
                )?;
                Ok(json!({
                    "day": q.day,
                    "edges": r.edges,
                    "unpaired_works": r.unpaired_works,
                    "unpaired_groups": r.unpaired_groups,
                    "frozen_works": r.frozen_works,
                    "questions": r.questions,
                    "verdict_withheld": r.verdict_withheld,
                }))
            }),
        )
        .route(
            "/api/pawchive/naming/preview",
            db_get_q(pawchive_naming_preview),
        )
        .route(
            "/api/pawchive/naming/apply",
            db_post_j(|c, b: NamingApplyRequest| -> ApiResult<Value> {
                let o = apply_naming_migration(c, &b)?;
                Ok(json!({
                    "status": "applied",
                    "revision": o.revision,
                    "previous_revision": o.previous_revision,
                    "semantic_version": o.semantic_version,
                    "folder_template": o.folder_template,
                    "image_template": o.image_template,
                    "attachment_template": o.attachment_template,
                }))
            }),
        )
        .route(
            "/api/pawchive/groups/index",
            db_post_j(pawchive_index_groups),
        )
        .route(
            "/api/pawchive/receipts",
            post(api_pawchive_external_receipt),
        )
        // /api/v1 compatibility mirrors
        .route("/api/v1/settings", settings_mr())
        .route("/api/v1/subscriptions", subs_mr())
        .route("/api/v1/subscriptions/{id}", del_sub_mr())
        .route("/api/v1/subscriptions/{id}/posts", sub_posts_mr())
        .route("/api/v1/status", get(|| async { Json(json!({"status": pawchive_sync_status()})) }))
        .route(
            "/api/v1/daily-summary",
            db_get_q(|c, q: PawchiveDailySummaryQueryParams| -> ApiResult<Value> {
                Ok(pawchive_daily_summary(c, &q.into())?)
            }),
        )
        .route("/api/v1/posts", post_list_mr())
        .route("/api/v1/posts/{id}/acquisition", acq_mr())
        .route("/api/v1/attempts", post(api_pawchive_create_attempt))
        .route("/api/v1/attempts/{attempt_id}/cancel", cancel_attempt_mr())
        .route("/api/v1/receipts", post(api_pawchive_external_receipt))
        // Netdisk & JDownloader local bridge routes
        .route(
            "/api/netdisk/settings",
            get(|State(s): State<AppState>| async move {
                s.spawn_blocking_json_roots(|c, r| {
                    let mut settings = load_netdisk_settings(c)?;
                    if settings.staging_dir.trim().is_empty() {
                        settings.staging_dir = effective_staging_dir(&settings, r);
                    }
                    Ok(json!(settings))
                })
                .await
            })
            .put(api_netdisk_save_settings),
        )
        .route(
            "/api/netdisk/token/rotate",
            db_post(|c| -> ApiResult<Value> { Ok(json!({"token": rotate_bridge_token(c)?})) }),
        )
        .route("/api/netdisk/script", post(api_netdisk_get_script))
        .route(
            "/api/netdisk/test",
            post(
                |State(s): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                    s.spawn_blocking_json(move |c| {
                        let settings = load_netdisk_settings(c)?;
                        let mut result = netdisk_connection_state(c, &settings)?;
                        result["enabled"] = json!(settings.enabled);
                        result["peer"] = json!(peer.to_string());
                        Ok(result)
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/netdisk/connection",
            db_get(|c| -> ApiResult<Value> {
                let settings = load_netdisk_settings(c)?;
                Ok(netdisk_connection_state(c, &settings)?)
            }),
        )
        .route(
            "/api/netdisk/connect",
            db_post(|c| -> ApiResult<Value> {
                let settings = load_netdisk_settings(c)?;
                if !settings.bridge_configured {
                    return Err(ApiError::conflict("尚未生成配对密钥，无法连接"));
                }
                set_netdisk_disconnected(c, false)?;
                Ok(netdisk_connection_state(c, &settings)?)
            }),
        )
        .route(
            "/api/netdisk/disconnect",
            db_post(|c| -> ApiResult<Value> {
                set_netdisk_disconnected(c, true)?;
                let settings = load_netdisk_settings(c)?;
                Ok(netdisk_connection_state(c, &settings)?)
            }),
        )
        .route(
            "/api/netdisk/path-check",
            db_post_j_roots(|c, r, req: NetdiskPathCheckRequest| -> ApiResult<Value> {
                let settings = load_netdisk_settings(c)?;
                let staging_dir = req
                    .staging_dir
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| effective_staging_dir(&settings, r));
                let import_dir = req.import_dir.unwrap_or(settings.import_dir);
                let staging = check_staging_dir(&staging_dir, r);
                let import = check_import_dir(&import_dir, r);
                let ok = staging["ok"] == json!(true) && import["ok"] == json!(true);
                Ok(json!({"ok": ok, "staging": staging, "import": import}))
            }),
        )
        .route(
            "/api/netdisk/jobs",
            db_get(|c| -> ApiResult<Value> {
                let tasks = list_bridge_tasks(c, 200)?;
                Ok(json!({"jobs": gallery_accel::netdisk::bridge_task_views(c, &tasks)?}))
            })
            .post(api_netdisk_create_job),
        )
        .route(
            "/api/netdisk/jobs/{task_id}/{action}",
            post(api_netdisk_job_control),
        )
        .route(
            "/api/netdisk/bridge/exchange",
            post(api_netdisk_bridge_exchange),
        )
        .route(
            "/api/netdisk/bridge/script",
            post(api_netdisk_bridge_script),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PawchiveDailySummaryQueryParams {
    #[serde(alias = "day")]
    date: Option<String>,
    hours: Option<u32>,
    tz_offset_minutes: Option<i32>,
    subscription_id: Option<i64>,
    artist_id: Option<i64>,
    #[serde(deserialize_with = "gallery_accel::route_params::deserialize_bool_lenient")]
    include_items: Option<bool>,
    max_posts: Option<usize>,
}

impl From<PawchiveDailySummaryQueryParams> for PawchiveDailySummaryQuery {
    fn from(q: PawchiveDailySummaryQueryParams) -> Self {
        Self {
            date: q.date,
            hours: q.hours,
            tz_offset_minutes: q.tz_offset_minutes,
            subscription_id: q.subscription_id,
            artist_id: q.artist_id,
            include_items: q.include_items,
            max_posts: q.max_posts,
        }
    }
}

#[derive(Deserialize)]
struct PawchiveSubscriptionBody {
    url: String,
    target_dir: Option<String>,
    parent_dir: Option<String>,
    since_date: Option<String>,
}

#[derive(Deserialize)]
struct PawchiveToggleBody {
    enabled: bool,
}

#[derive(Deserialize)]
struct PawchiveModeBody {
    mode: Option<String>,
}

fn require_loopback_write(
    state: &AppState,
    peer: SocketAddr,
    forbidden_msg: &str,
) -> ApiResult<()> {
    state.require_writes()?;
    if !peer.ip().is_loopback() {
        return Err(ApiError::forbidden(forbidden_msg));
    }
    Ok(())
}

fn effective_staging_dir(settings: &NetdiskSettings, roots: &MediaRoots) -> String {
    if !settings.staging_dir.trim().is_empty() {
        settings.staging_dir.clone()
    } else {
        resolve_netdisk_staging_directory(roots)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

fn map_non_db_err(error: anyhow::Error, status: StatusCode) -> ApiError {
    if error.downcast_ref::<rusqlite::Error>().is_some() {
        ApiError::from(error)
    } else {
        ApiError::new(status, error.to_string())
    }
}

fn add_pawchive_subscription(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    body: PawchiveSubscriptionBody,
) -> ApiResult<Value> {
    let subscription = add_subscription_from_url_with_parent(
        conn,
        &body.url,
        body.target_dir.as_deref(),
        body.parent_dir.as_deref(),
        body.since_date.as_deref(),
        roots,
    )
    .map_err(|error| {
        let message = error.to_string();
        if [
            "unrecognized archive domain",
            "invalid creator url",
            "expected URL pattern",
            "invalid folder name",
            "invalid parent directory",
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix))
        {
            return ApiError::bad_request(message);
        }
        ApiError::from(error)
    })?;
    Ok(json!({"subscription": subscription}))
}

async fn launch_pawchive_round(
    state: &AppState,
    trigger: SyncTrigger,
    subscription_id: Option<i64>,
    reconcile_only: bool,
) -> ApiResult {
    state.require_writes()?;
    if let Some(id) = subscription_id {
        state
            .spawn_blocking_read(move |conn| {
                if get_subscription(conn, id)?.is_none() {
                    return Err(ApiError::not_found("subscription not found"));
                }
                Ok(())
            })
            .await?;
    }
    if !try_begin_pawchive_sync(trigger) {
        return Err(ApiError::conflict("sync already running"));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::spawn(async move {
        let result = if reconcile_only {
            tokio::task::spawn_blocking(move || {
                run_pawchive_reconcile(&pool, "manual", subscription_id)
            })
            .await
            .unwrap_or_else(|error| Err(anyhow::anyhow!("reconcile task failed: {error}")))
        } else {
            run_pawchive_sync(pool, roots, trigger, subscription_id).await
        };
        finish_pawchive_sync(result);
    });
    Ok(Json(
        json!({"started": true, "status": pawchive_sync_status()}),
    ))
}

/// Record an external downloader delivery receipt (loopback bridge only).
async fn api_pawchive_external_receipt(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(receipt): Json<ExternalReceipt>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_loopback_write(
        &state,
        peer,
        "receipts are accepted from the local bridge only",
    )?;
    state
        .spawn_blocking_write_roots(move |conn, roots| {
            match record_external_receipt(conn, &receipt, roots, None) {
                Ok(ReceiptOutcome::Recorded) => Ok((
                    StatusCode::OK,
                    Json(json!({"recorded": true, "settled": receipt.result == "completed"})),
                )),
                Ok(ReceiptOutcome::Duplicate) => Ok((
                    StatusCode::OK,
                    Json(json!({"recorded": false, "duplicate": true})),
                )),
                Ok(ReceiptOutcome::Stale) => Err(ApiError::conflict(
                    "receipt does not cover the post's current manifest",
                )),
                Ok(ReceiptOutcome::Rejected(reason)) => Ok((
                    StatusCode::ACCEPTED,
                    Json(json!({"recorded": true, "settled": false, "reason": reason})),
                )),
                Ok(ReceiptOutcome::NotFound) => Err(ApiError::not_found("post not found")),
                Err(error) => {
                    let message = error.to_string();
                    if message.contains("outside authorized media roots") {
                        return Err(ApiError::bad_request(message));
                    }
                    Err(ApiError::from(error))
                }
            }
        })
        .await
}

#[derive(Debug, Deserialize)]
struct AuditEvidenceQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct PawchivePostsQuery {
    day: Option<String>,
    cursor: Option<i64>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct PawchiveDecisionBody {
    action: String,
    reason: Option<String>,
    bound_path: Option<String>,
    expected_manifest_version: Option<i64>,
}

fn pawchive_post_decision(
    conn: &rusqlite::Connection,
    id: i64,
    body: PawchiveDecisionBody,
) -> ApiResult<Value> {
    let Some(action) = PostDecisionAction::parse(&body.action) else {
        return Err(ApiError::bad_request("unknown decision action"));
    };
    match record_post_decision(
        conn,
        id,
        action,
        body.reason.as_deref().unwrap_or(""),
        body.bound_path.as_deref().unwrap_or(""),
        body.expected_manifest_version,
    )? {
        DecisionOutcome::Applied(assessment) => Ok(json!({
            "applied": true,
            "action": action.as_str(),
            "assessment": assessment,
        })),
        DecisionOutcome::Conflict {
            current_manifest_version,
        } => Err(ApiError::json(
            StatusCode::CONFLICT,
            json!({
                "error": "manifest changed",
                "current_manifest_version": current_manifest_version,
            }),
        )),
        DecisionOutcome::NotFound => Err(ApiError::not_found("post not found")),
    }
}

#[derive(Deserialize)]
struct AcceptanceBody {
    reason: Option<String>,
    bound_path: Option<String>,
}

fn pawchive_post_acquisition(conn: &rusqlite::Connection, id: i64) -> ApiResult<Value> {
    let settings = get_pawchive_settings(conn)?;
    let Some(demand) = demand_set(conn, id, &settings)? else {
        return Err(ApiError::not_found("post not found"));
    };
    let assessment = assess_work_from_ledger(conn, &demand.work_id)?;
    let integrity = assess_post(conn, id, &settings)?;
    let links = list_work_group_links(conn, id)?;
    let association: Vec<Value> = links
        .iter()
        .map(|(group_id, basis, _, shared)| {
            json!({"group_id": group_id, "basis": basis, "shared": shared})
        })
        .collect();
    let mut bases: Vec<&str> = links.iter().map(|(_, b, _, _)| b.as_str()).collect();
    bases.sort_unstable();
    bases.dedup();
    let match_basis = match bases.as_slice() {
        [only] => Value::String((*only).to_string()),
        _ => Value::Null,
    };

    Ok(json!({
        "work_id": demand.work_id,
        "manifest_id": demand.manifest_id,
        "completeness": assessment.as_ref().map(|a| a.completeness.as_str()).unwrap_or("unknown"),
        "manifest_complete": assessment.as_ref().is_some_and(|a| a.manifest_complete),
        "requested_resources": demand.requested_resources,
        "acquired_resources": demand.acquired_resources,
        "user_confirmed_resources": demand.user_confirmed_resources,
        "user_ignored_resources": demand.user_ignored_resources,
        "required_resources": demand.required_resources,
        "blocked_by_ambiguity": demand.blocked_by_ambiguity,
        "blocked_reason": demand.blocked_reason,
        "acquired_resource_versions": assessment.as_ref().map(|a| a.acquired_resource_versions.clone()).unwrap_or_default(),
        "covered_resource_versions": assessment.as_ref().map(|a| a.covered_resource_versions.clone()).unwrap_or_default(),
        "unproven_resource_versions": assessment.as_ref().map(|a| a.unproven_resource_versions.clone()).unwrap_or_default(),
        "requires_fetch": assessment.as_ref().map(|a| a.requires_fetch.clone()).unwrap_or_default(),
        "needs_confirmation": assessment.as_ref().is_some_and(|a| a.needs_confirmation),
        "reason_codes": assessment.as_ref().map(|a| a.reason_codes.clone()).unwrap_or_else(|| vec![LEDGER_REASON_UNKNOWN_WORK.to_string()]),
        "association": association,
        "match_basis": match_basis,
        "integrity": {
            "state": integrity.state.as_str(),
            "reason": integrity.reason,
            "required_assets": integrity.required_assets,
            "proven_assets": integrity.proven_assets,
            "unverified_assets": integrity.unverified_assets,
            "missing_assets": integrity.missing_assets,
            "deferred_assets": integrity.deferred_assets,
            "integrity_failed_assets": integrity.integrity_failed_assets,
            "external_pending": integrity.external_pending,
        },
    }))
}

#[derive(Deserialize)]
struct ContentGroupsQuery {
    scope: Option<String>,
    day: Option<String>,
    #[serde(
        default,
        deserialize_with = "gallery_accel::route_params::deserialize_bool_lenient"
    )]
    include_gone: Option<bool>,
}

#[derive(Deserialize)]
struct GroupLocationBody {
    relative_path: String,
    manual: Option<bool>,
    source_operation: Option<String>,
}

#[derive(Deserialize)]
struct StablePostsQuery {
    subscription_id: Option<i64>,
    cursor: Option<String>,
    limit: Option<i64>,
    day: Option<String>,
    state: Option<String>,
    search: Option<String>,
    artist_id: Option<i64>,
}

#[derive(Deserialize)]
struct NamingPreviewQuery {
    work_key: i64,
}

fn pawchive_naming_preview(
    conn: &rusqlite::Connection,
    query: NamingPreviewQuery,
) -> ApiResult<Value> {
    let row: Option<(WorkNamingContext, Option<i64>)> = conn
        .query_row(
            "SELECT s.site_id, s.service, s.user_id, p.post_id, p.title, p.published_at,
                    a.name, s.artist_id
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             LEFT JOIN artists a ON a.id = s.artist_id
             WHERE p.id = ?1",
            params![query.work_key],
            |row| {
                let published: Option<String> = row.get(5)?;
                let date = published
                    .as_deref()
                    .and_then(|v| v.get(..10))
                    .unwrap_or_default()
                    .to_string();
                let date_precision = if date.is_empty() {
                    DatePrecision::Unknown
                } else {
                    DatePrecision::Day
                };
                Ok((
                    WorkNamingContext {
                        site: row.get(0)?,
                        service: row.get(1)?,
                        creator_id: row.get(2)?,
                        post_id: row.get(3)?,
                        title: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        artist: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        date,
                        raw_published: published.unwrap_or_default(),
                        date_basis: "published".to_string(),
                        date_precision,
                        ..WorkNamingContext::default()
                    },
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    let Some((context, artist_id)) = row else {
        return Err(ApiError::not_found("post not found"));
    };
    let preview = plan_naming_migration(conn, query.work_key, &context, artist_id)?;
    Ok(json!({"work_key": query.work_key, "preview": preview}))
}

fn validate_path_common(path: &FsPath, label: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{label}必须是绝对路径"));
    }
    validate_dir_guards(path, label)
}

/// Data-dir / system-dir guards shared by settings save and the path checks.
fn validate_dir_guards(path: &FsPath, label: &str) -> Result<(), String> {
    if gallery_accel::media_roots::is_persistent_data_path(path) {
        return Err(format!("{label}不能在程序数据目录内"));
    }
    if gallery_accel::media_roots::is_system_directory(path) {
        return Err(format!("{label}不能在系统目录内"));
    }
    Ok(())
}

fn validate_dir_common(raw: &str, label: &str) -> Result<PathBuf, String> {
    gallery_accel::netdisk::validate_download_directory(raw, label).map_err(|e| e.to_string())?;
    let path = PathBuf::from(raw);
    validate_path_common(&path, label)?;
    Ok(path)
}

fn validate_netdisk_settings_directories(
    settings: &NetdiskSettings,
    roots: &MediaRoots,
) -> ApiResult<()> {
    for (label, raw) in [
        ("暂存目录", settings.staging_dir.trim()),
        ("入库目录", settings.import_dir.trim()),
    ] {
        if !raw.is_empty() {
            gallery_accel::netdisk::validate_download_directory(raw, label)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            validate_dir_guards(FsPath::new(raw), label).map_err(ApiError::bad_request)?;
        }
    }
    let staging = settings.staging_dir.trim();
    if !staging.is_empty() {
        let staging_path = FsPath::new(staging);
        if path_under_authorized_roots(staging_path, roots)
            && !is_default_root_staging_dir(staging_path, roots)
        {
            return Err(ApiError::bad_request("暂存目录不能在媒体扫描根内"));
        }
    }
    Ok(())
}

async fn api_netdisk_save_settings(
    State(state): State<AppState>,
    Json(mut settings): Json<NetdiskSettings>,
) -> ApiResult {
    state
        .spawn_blocking_write_json_roots(move |conn, roots| {
            if settings.staging_dir.trim().is_empty() {
                if let Some(default_staging) = resolve_netdisk_staging_directory(roots) {
                    let _ = std::fs::create_dir_all(&default_staging);
                    settings.staging_dir = default_staging.to_string_lossy().to_string();
                }
            }
            validate_netdisk_settings_directories(&settings, roots)?;
            save_netdisk_settings(conn, &settings).map_err(|error| {
                if error.downcast_ref::<rusqlite::Error>().is_some() {
                    return ApiError::from(error);
                }
                let message = error.to_string();
                if message.contains("能力握手") {
                    return ApiError::conflict(message);
                }
                if message.contains("必须是绝对路径")
                    || message.contains("数据目录")
                    || message.contains("系统目录")
                {
                    return ApiError::bad_request(message);
                }
                ApiError::from(error)
            })?;
            Ok(json!({"saved": true, "staging_dir": settings.staging_dir}))
        })
        .await
}

#[derive(Deserialize)]
struct NetdiskScriptRequest {
    token: Option<String>,
    base_url: Option<String>,
    mode: Option<String>,
}

async fn api_netdisk_get_script(
    State(state): State<AppState>,
    Json(req): Json<NetdiskScriptRequest>,
) -> ApiResult {
    state.require_writes()?;
    let mode = match req
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("loader")
    {
        "loader" => "loader",
        "standalone" => "standalone",
        other => {
            return Err(ApiError::bad_request(format!(
                "unsupported script mode '{other}'; expected 'loader' or 'standalone'"
            )));
        }
    };
    let explicit_base = req
        .base_url
        .as_deref()
        .filter(|s| !s.chars().all(|c| c == ' '));
    let resolved_base = if mode == "loader" {
        normalize_loopback_base_url(explicit_base.unwrap_or("http://127.0.0.1:8899"))
            .map_err(|e| ApiError::bad_request(e.to_string()))?
    } else {
        explicit_base
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("http://127.0.0.1:8899")
            .to_string()
    };
    state
        .spawn_blocking_write_json(move |conn| {
            let token = if let Some(t) = req.token.filter(|s| !s.trim().is_empty()) {
                if !verify_bridge_token(conn, &t)? {
                    return Err(ApiError::unauthorized("invalid bridge pairing token"));
                }
                remember_bridge_token(conn, &t)?;
                t.trim().to_string()
            } else if let Some(token) = saved_bridge_token(conn)? {
                token
            } else if load_netdisk_settings(conn)?.bridge_configured {
                return Err(ApiError::conflict(
                    "等待 JD 回传现有配对；如旧脚本已丢失，请重置配对",
                ));
            } else {
                rotate_bridge_token(conn)?
            };
            let mut body = json!({
                "script": if mode == "standalone" {
                    generate_event_scripter_script(&token, &resolved_base)
                } else {
                    generate_event_scripter_loader(&token, &resolved_base)
                },
                "token": token,
                "mode": mode,
                "script_version": NETDISK_SCRIPT_VERSION,
                "script_revision": bridge_script_revision(),
            });
            if mode == "loader" {
                body["loader_version"] = json!(NETDISK_LOADER_VERSION);
            }
            Ok(body)
        })
        .await
}

fn netdisk_connection_state(
    conn: &rusqlite::Connection,
    settings: &NetdiskSettings,
) -> anyhow::Result<Value> {
    let disconnected = netdisk_is_disconnected(conn)?;
    let bridge_id = default_bridge_identity();
    let session = latest_bridge_session(conn, bridge_id)?;
    let handshaked = settings.bridge_configured && !disconnected && session.is_some();
    let last_seen: Option<i64> = conn
        .query_row(
            "SELECT CAST(updated_at AS INTEGER) FROM netdisk_bridge_sessions
             WHERE bridge_id = ?1 AND handshaked = 1
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            [bridge_id],
            |row| row.get(0),
        )
        .optional()?;
    let capabilities: Option<BridgeCapabilities> = handshaked
        .then(|| {
            conn.query_row(
                "SELECT capabilities FROM netdisk_bridge_sessions
                 WHERE bridge_id = ?1 AND session_id = ?2",
                params![bridge_id, session],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str::<BridgeCapabilities>(&raw).ok())
        })
        .flatten();
    let auto_start_enabled = capabilities
        .as_ref()
        .and_then(|c| c.linkgrabber_auto_start_enabled);
    let script_version = capabilities
        .as_ref()
        .map(|c| c.script_version.trim())
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let move_isolated = bridge_move_is_isolated(conn, bridge_id)?;
    let state = if !settings.bridge_configured {
        "未配置"
    } else if disconnected {
        "已断开"
    } else if handshaked {
        "已连接"
    } else if last_seen.is_some() {
        "设备离线"
    } else {
        "连接中"
    };
    Ok(json!({
        "state": state,
        "connected": handshaked,
        "disconnected": disconnected,
        "bridge_configured": settings.bridge_configured,
        "handshaked": handshaked,
        "move_isolated": handshaked && move_isolated,
        "auto_start_enabled": auto_start_enabled,
        "last_seen": last_seen,
        "session_id": if handshaked { session } else { None },
        "protocol_version": NETDISK_PROTOCOL_VERSION,
        "script_version": script_version,
        "latest_script_version": NETDISK_SCRIPT_VERSION,
        "script_revision": bridge_script_revision(),
    }))
}

#[derive(Deserialize)]
struct NetdiskPathCheckRequest {
    staging_dir: Option<String>,
    import_dir: Option<String>,
}

/// Only `<authorized_root>/.staging` (direct child skipped by scanner) may sit inside a media root.
fn is_default_root_staging_dir(path: &FsPath, roots: &MediaRoots) -> bool {
    if path.file_name().and_then(|n| n.to_str()) != Some(".staging") {
        return false;
    }
    let Some(parent_canon) = path
        .parent()
        .and_then(|p| gallery_accel::fs_util::safe_canonicalize(p).ok())
    else {
        return false;
    };
    roots.allowed_roots().iter().any(|root| {
        gallery_accel::fs_util::safe_canonicalize(root)
            .ok()
            .is_some_and(|root_canon| root_canon == parent_canon)
    })
}

pub(super) fn check_staging_dir(raw: &str, roots: &MediaRoots) -> Value {
    let trimmed = raw.trim();
    let path = if trimmed.is_empty() {
        let Some(p) = resolve_netdisk_staging_directory(roots) else {
            return json!({"ok": false, "reason": "暂存目录未填写"});
        };
        if let Err(reason) = validate_path_common(&p, "暂存目录") {
            return json!({"ok": false, "reason": reason});
        }
        p
    } else {
        match validate_dir_common(trimmed, "暂存目录") {
            Ok(p) => p,
            Err(reason) => return json!({"ok": false, "reason": reason}),
        }
    };
    if path_under_authorized_roots(&path, roots) && !is_default_root_staging_dir(&path, roots) {
        return json!({"ok": false, "reason": "暂存目录不能在媒体扫描根内"});
    }
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return json!({"ok": false, "reason": "暂存目录不能是符号链接"});
    }
    if let Err(error) = std::fs::create_dir_all(&path) {
        return json!({"ok": false, "reason": format!("暂存目录不可创建：{error}")});
    }
    let probe = path.join(format!(
        ".gallery-netdisk-probe-{}",
        uuid::Uuid::new_v4().simple()
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            json!({"ok": true, "reason": ""})
        }
        Err(error) => json!({"ok": false, "reason": format!("暂存目录不可写：{error}")}),
    }
}

pub(super) fn check_import_dir(raw: &str, roots: &MediaRoots) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({"ok": true, "reason": "未指定，使用任务目标目录"});
    }
    let path = match validate_dir_common(trimmed, "入库目录") {
        Ok(p) => p,
        Err(reason) => return json!({"ok": false, "reason": reason}),
    };
    if !path_under_authorized_roots(&path, roots) {
        return json!({"ok": false, "reason": "入库目录不在授权媒体根内"});
    }
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            json!({"ok": true, "reason": ""})
        }
        Ok(_) => json!({"ok": false, "reason": "入库目录不是普通目录"}),
        Err(error) => json!({"ok": false, "reason": format!("入库目录不可访问：{error}")}),
    }
}

fn parse_bridge_form_or_json(
    content_type: &str,
    body_bytes: &[u8],
    field2: &str,
) -> ApiResult<(Option<String>, Option<Value>)> {
    let is_form = content_type.contains("application/x-www-form-urlencoded")
        || body_bytes.starts_with(b"token=")
        || body_bytes.starts_with(format!("{field2}=").as_bytes());
    if is_form {
        let (mut token, mut val) = (None, None);
        for (k, v) in url::form_urlencoded::parse(body_bytes) {
            if k == "token" {
                token = Some(v.into_owned());
            } else if k == field2 {
                val = Some(Value::String(v.into_owned()));
            }
        }
        return Ok((token, val));
    }
    let obj: Value = serde_json::from_slice(body_bytes)
        .map_err(|e| ApiError::bad_request(format!("invalid request JSON: {e}")))?;
    let token = obj.get("token").and_then(Value::as_str).map(str::to_string);
    let val = obj.get(field2).cloned();
    Ok((token, val))
}

fn prepare_bridge_request(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    body_len: usize,
    max_bytes: usize,
    loopback_msg: &str,
    limit_msg: &str,
) -> ApiResult<String> {
    require_loopback_write(state, peer, loopback_msg)?;
    if body_len > max_bytes {
        return Err(ApiError::payload_too_large(limit_msg));
    }
    Ok(headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string())
}

async fn api_netdisk_bridge_exchange(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> ApiResult {
    let content_type = prepare_bridge_request(
        &state,
        peer,
        &headers,
        body_bytes.len(),
        1024 * 1024,
        "bridge exchange is accepted from loopback only",
        "payload exceeds 1MB limit",
    )?;

    let (response, pending) = state
        .spawn_blocking_write_roots(move |conn, roots| {
            if netdisk_is_disconnected(conn)? {
                return Err(ApiError::conflict("网盘下载已断开连接，不再接受桥接交换"));
            }
            let (token_opt, raw_payload) =
                parse_bridge_form_or_json(&content_type, &body_bytes, "payload")?;
            let (Some(token), Some(raw_val)) = (token_opt, raw_payload) else {
                return Err(ApiError::bad_request("missing token or payload"));
            };
            let payload: BridgeExchangePayload = if let Some(s) = raw_val.as_str() {
                serde_json::from_str(s)
                    .map_err(|e| ApiError::bad_request(format!("invalid payload JSON: {e}")))?
            } else {
                serde_json::from_value(raw_val)
                    .map_err(|e| ApiError::bad_request(format!("invalid payload JSON: {e}")))?
            };
            if !verify_bridge_token(conn, &token)? {
                return Err(ApiError::unauthorized("invalid bridge pairing token"));
            }
            let decoded_len = serde_json::to_vec(&payload).map_or(0, |b| b.len());
            if decoded_len > NETDISK_BRIDGE_PAYLOAD_MAX_BYTES {
                return Err(ApiError::payload_too_large(format!(
                    "decoded payload exceeds {NETDISK_BRIDGE_PAYLOAD_MAX_BYTES} bytes"
                )));
            }
            let response = process_bridge_exchange(conn, &payload, roots)?;
            remember_bridge_token(conn, &token)?;
            let pending =
                gallery_accel::netdisk_import::pending_auto_imports(conn, &payload.bridge_id)?;
            Ok((response, pending))
        })
        .await?;

    if !pending.is_empty() {
        let (pool, db_path, roots, scan) = (
            Arc::clone(&state.pool),
            state.db_path.clone(),
            state.roots.clone(),
            Arc::clone(&state.scan),
        );
        tokio::task::spawn_blocking(move || match open_ml_conn(&pool, &db_path) {
            Ok(conn) => {
                for id in pending {
                    if !load_netdisk_settings(&conn).is_ok_and(|s| s.enabled && s.auto_import) {
                        break;
                    }
                    if let Ok(Some(task)) = load_bridge_task(&conn, &id) {
                        if let Err(err) =
                            gallery_accel::netdisk_import::import_task(&conn, &task, &roots, &scan)
                        {
                            log_warn!("JD task {} import deferred: {err}", task.task_id);
                        }
                    }
                }
            }
            Err(error) => log_warn!("JD background import skipped: failed to open db: {error}"),
        });
    }
    Ok(Json(json!(response)))
}

async fn api_netdisk_bridge_script(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> ApiResult {
    let content_type = prepare_bridge_request(
        &state,
        peer,
        &headers,
        body_bytes.len(),
        NETDISK_BRIDGE_SCRIPT_BODY_MAX_BYTES,
        "bridge script bundle is accepted from loopback only",
        "request body exceeds 16KB limit",
    )?;
    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    state
        .spawn_blocking_write_json(move |conn| {
            if netdisk_is_disconnected(conn)? {
                return Err(ApiError::conflict("网盘下载已断开连接，不再提供桥接脚本"));
            }
            let (token_opt, base_url_val) =
                parse_bridge_form_or_json(&content_type, &body_bytes, "base_url")?;
            let token = token_opt
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .ok_or_else(|| ApiError::bad_request("missing bridge pairing token"))?;
            if !verify_bridge_token(conn, &token)? {
                return Err(ApiError::unauthorized("invalid bridge pairing token"));
            }
            let base_url_opt = base_url_val
                .as_ref()
                .and_then(Value::as_str)
                .filter(|s| !s.chars().all(|c| c == ' '));
            let effective_base_url = match base_url_opt {
                Some(explicit) => normalize_loopback_base_url(explicit)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?,
                None => host_header
                    .as_deref()
                    .filter(|h| !h.chars().all(|c| c == ' '))
                    .and_then(|h| {
                        normalize_loopback_base_url(&format!("http://{}", h.trim_matches(' '))).ok()
                    })
                    .unwrap_or_else(|| "http://127.0.0.1:8899".to_string()),
            };
            remember_bridge_token(conn, &token)?;
            Ok(json!(signed_bridge_script_bundle(
                &token,
                &effective_base_url
            )?))
        })
        .await
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct NetdiskJobRequest {
    post_id: Option<i64>,
    post_ids: Vec<i64>,
    artist_id: Option<i64>,
    title: Option<String>,
    date: Option<String>,
    bridge_id: Option<String>,
    links: Vec<String>,
    link: Option<String>,
    password: Option<String>,
    auto_start: Option<bool>,
    force: bool,
}

fn bridge_task_conflict(msg: &str, task_id: String, state: String) -> ApiError {
    ApiError::json(
        StatusCode::CONFLICT,
        json!({"error": msg, "existing_task_id": task_id, "state": state}),
    )
}

fn active_post_bridge_task(
    conn: &rusqlite::Connection,
    post_id: i64,
) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT task_id, state FROM netdisk_bridge_tasks
         WHERE post_id = ?1 AND state IN (?2, ?3)
         ORDER BY created_at DESC LIMIT 1",
        params![post_id, BRIDGE_TASK_REGISTERED, BRIDGE_TASK_SUBMITTED],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn build_job_created_response(
    task: Option<&BridgeTask>,
    bridge_id: &str,
    session_id: &str,
    job_ids: Vec<String>,
    first_submitted: bool,
    submitted: bool,
    submitted_count: Option<usize>,
    skipped: Vec<Value>,
    command_id: &str,
    submit_error: &str,
    auto_start: bool,
) -> (StatusCode, Json<Value>) {
    let mut body = json!({
        "task_id": task.map_or("", |t| t.task_id.as_str()),
        "job_ids": job_ids,
        "package_name": task.map(BridgeTask::package_name).unwrap_or_default(),
        "bridge_id": task.map_or(bridge_id, |t| t.bridge_id.as_str()),
        "session_id": task.map_or(session_id, |t| t.session_id.as_str()),
        "work_id": task.map_or("", |t| t.work_id.as_str()),
        "manifest_version": task.map_or(0, |t| t.manifest_version),
        "links": task.map_or(&[][..], |t| t.links.as_slice()),
        "state": if first_submitted { BRIDGE_TASK_SUBMITTED } else { task.map_or("", |t| t.state.as_str()) },
        "status": "queued",
        "submitted": submitted,
        "skipped": skipped,
        "command_id": command_id,
        "submit_error": submit_error,
        "auto_start": auto_start,
    });
    if let Some(cnt) = submitted_count {
        body["submitted_count"] = json!(cnt);
    }
    (StatusCode::CREATED, Json(body))
}

fn submit_and_build_single_job_response(
    conn: &rusqlite::Connection,
    task: &BridgeTask,
    should_auto_start: bool,
    staging_dir: &str,
) -> (StatusCode, Json<Value>) {
    let (mut submitted, mut submit_error, mut command_id) = (false, String::new(), String::new());
    if should_auto_start && !task.links.is_empty() {
        match submit_bridge_task(conn, task, staging_dir) {
            Ok(id) => {
                submitted = true;
                command_id = id;
            }
            Err(error) => submit_error = error.to_string(),
        }
    }
    build_job_created_response(
        Some(task),
        &task.bridge_id,
        &task.session_id,
        vec![task.task_id.clone()],
        submitted,
        submitted,
        None,
        Vec::new(),
        &command_id,
        &submit_error,
        should_auto_start,
    )
}

async fn api_netdisk_create_job(
    State(state): State<AppState>,
    Json(mut req): Json<NetdiskJobRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state
        .spawn_blocking_write_roots(move |conn, roots| {
            let settings = load_netdisk_settings(conn)?;
            if !settings.enabled {
                return Err(ApiError::conflict("网盘下载未开启"));
            }
            let bridge_id = req
                .bridge_id
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| default_bridge_identity().to_string());
            let Some(session_id) = latest_bridge_session(conn, &bridge_id)? else {
                return Err(ApiError::conflict("本地下载器桥尚未配对，无法登记任务"));
            };

            if let Some(single_link) = req.link.take() {
                let trimmed = single_link.trim().to_string();
                if !trimmed.is_empty() {
                    req.links.push(trimmed);
                }
            }
            req.links = req
                .links
                .into_iter()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            if req
                .links
                .iter()
                .any(|l| !l.starts_with("http://") && !l.starts_with("https://"))
            {
                return Err(ApiError::bad_request("仅支持 http:// 或 https:// 协议链接"));
            }

            let should_auto_start = req.auto_start.unwrap_or(settings.auto_start);
            let staging_dir = effective_staging_dir(&settings, roots);
            let mut target_post_ids = req.post_ids.clone();
            if let Some(pid) = req.post_id {
                if !target_post_ids.contains(&pid) {
                    target_post_ids.insert(0, pid);
                }
            }
            if target_post_ids.is_empty() && !req.links.is_empty() {
                let mut stmt = conn.prepare(
                    "SELECT id, COALESCE(external_links, '[]') FROM kemono_posts
                     WHERE instr(COALESCE(external_links, ''), ?1) > 0
                     ORDER BY id DESC",
                )?;
                let mut matched_pid = None;
                for row in stmt.query_map(params![&req.links[0]], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })? {
                    let (pid, raw_links) = row?;
                    let parsed = parse_normalized_json_links(&raw_links);
                    if req.links.iter().all(|n| parsed.iter().any(|k| k == n)) {
                        matched_pid = Some(pid);
                        break;
                    }
                }
                if let Some(pid) = matched_pid {
                    target_post_ids.push(pid);
                } else if let Some(artist_id) = req.artist_id {
                    if !req.force {
                        let mut stmt = conn.prepare(
                            "SELECT task_id, state, COALESCE(links, '[]')
                             FROM netdisk_bridge_tasks
                             WHERE post_id = 0 AND state IN (?1, ?2)
                             ORDER BY created_at DESC",
                        )?;
                        for row in stmt.query_map(
                            params![BRIDGE_TASK_REGISTERED, BRIDGE_TASK_SUBMITTED],
                            |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                ))
                            },
                        )? {
                            let (task_id, state, raw_links) = row?;
                            let parsed = parse_normalized_json_links(&raw_links);
                            if req.links.iter().any(|n| parsed.iter().any(|k| k == n)) {
                                return Err(bridge_task_conflict(
                                    "该分享链接已有投递任务正在进行中",
                                    task_id,
                                    state,
                                ));
                            }
                        }
                    }
                    let task = create_adhoc_bridge_task(
                        conn,
                        &bridge_id,
                        &session_id,
                        artist_id,
                        req.title.as_deref(),
                        req.date.as_deref(),
                        &req.links,
                        req.password.as_deref(),
                    )
                    .map_err(|e| map_non_db_err(e, StatusCode::BAD_REQUEST))?;
                    return Ok(submit_and_build_single_job_response(
                        conn,
                        &task,
                        should_auto_start,
                        &staging_dir,
                    ));
                } else {
                    return Err(ApiError::bad_request(
                        "未在画库中找到包含此链接的作品记录，无法确定归属",
                    ));
                }
            }
            if target_post_ids.is_empty() {
                return Err(ApiError::bad_request("缺少作品 ID 或分享链接"));
            }
            if target_post_ids.len() > PAWCHIVE_FILTER_SELECTION_MAX_POSTS {
                return Err(ApiError::bad_request(format!(
                    "一次最多投递 {PAWCHIVE_FILTER_SELECTION_MAX_POSTS} 篇作品"
                )));
            }

            if target_post_ids.len() == 1 {
                let pid = target_post_ids[0];
                if !req.force {
                    if let Some((task_id, state)) = active_post_bridge_task(conn, pid)? {
                        return Err(bridge_task_conflict(
                            "该作品已有投递任务正在进行中",
                            task_id,
                            state,
                        ));
                    }
                }
                let task = create_bridge_task(
                    conn,
                    &bridge_id,
                    &session_id,
                    pid,
                    &req.links,
                    req.password.as_deref(),
                )
                .map_err(|e| map_non_db_err(e, StatusCode::BAD_REQUEST))?;
                return Ok(submit_and_build_single_job_response(
                    conn,
                    &task,
                    should_auto_start,
                    &staging_dir,
                ));
            }

            // Batch handling
            let (mut job_ids, mut skipped, mut first_task, mut submitted_count) =
                (Vec::new(), Vec::new(), None, 0);
            for pid in target_post_ids {
                if !req.force {
                    if let Some((task_id, _)) = active_post_bridge_task(conn, pid)? {
                        skipped.push(json!({
                            "post_id": pid, "reason": "已有进行中任务", "task_id": task_id
                        }));
                        continue;
                    }
                }
                match create_bridge_task(
                    conn,
                    &bridge_id,
                    &session_id,
                    pid,
                    &[],
                    req.password.as_deref(),
                ) {
                    Ok(task) => {
                        let submitted = should_auto_start
                            && !task.links.is_empty()
                            && submit_bridge_task(conn, &task, &staging_dir).is_ok();
                        if submitted {
                            submitted_count += 1;
                        }
                        job_ids.push(task.task_id.clone());
                        if first_task.is_none() {
                            first_task = Some((task, submitted));
                        }
                    }
                    Err(err) => skipped.push(json!({"post_id": pid, "reason": err.to_string()})),
                }
            }

            let (first_t, first_sub) = match first_task.as_ref() {
                Some((t, sub)) => (Some(t), *sub),
                None => (None, false),
            };
            Ok(build_job_created_response(
                first_t,
                &bridge_id,
                &session_id,
                job_ids,
                first_sub,
                submitted_count > 0,
                Some(submitted_count),
                skipped,
                "",
                "",
                should_auto_start,
            ))
        })
        .await
}

#[derive(Deserialize)]
struct NetdiskJobControl {
    #[serde(default)]
    link_ids: Vec<String>,
}

async fn api_netdisk_job_control(
    State(state): State<AppState>,
    Path((task_id, action)): Path<(String, String)>,
    Json(body): Json<NetdiskJobControl>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.require_writes()?;
    if !matches!(
        action.as_str(),
        "start" | "retry" | "import" | "pause" | "resume" | "remove"
    ) {
        return Err(ApiError::bad_request(format!(
            "unknown job action: {action}"
        )));
    }
    let scan = Arc::clone(&state.scan);
    state
        .spawn_blocking_write_roots(move |conn, roots| {
            let Some(task) = load_bridge_task(conn, &task_id)? else {
                return Err(ApiError::not_found("job not found"));
            };
            let queue_cmd = |cmd: &str| {
                queue_bridge_command(
                    conn,
                    &task.bridge_id,
                    &task.task_id,
                    cmd,
                    &json!({"link_ids": body.link_ids}),
                )
            };
            let reset_retry_and_import = || -> anyhow::Result<(i64, i64)> {
                let _ = conn.execute(
                    "UPDATE netdisk_import_status SET retry_count = 0 WHERE task_id = ?1",
                    params![task.task_id],
                );
                let (_, total) = gallery_accel::netdisk_import::task_import_state(conn, &task)?;
                let linked =
                    gallery_accel::netdisk_import::import_task_manual(conn, &task, roots, &scan)?;
                Ok((linked, total))
            };
            match action.as_str() {
                "start" => {
                    let staging_dir = effective_staging_dir(&load_netdisk_settings(conn)?, roots);
                    let command_id = submit_bridge_task(conn, &task, &staging_dir)
                        .map_err(|e| map_non_db_err(e, StatusCode::CONFLICT))?;
                    Ok((
                        StatusCode::ACCEPTED,
                        Json(json!({
                            "command_id": command_id,
                            "action": "start",
                            "state": BRIDGE_TASK_SUBMITTED,
                        })),
                    ))
                }
                "retry" => {
                    if task.state == BRIDGE_TASK_REMOVED {
                        return Err(ApiError::conflict("任务已移除，无法重试"));
                    }
                    let (linked, total) =
                        gallery_accel::netdisk_import::task_import_state(conn, &task)?;
                    if task.state == BRIDGE_TASK_SETTLED && total > 0 && linked == total {
                        return Err(ApiError::conflict("任务资源已入库，无需重试"));
                    }
                    if task.state == BRIDGE_TASK_SETTLED {
                        let (linked_now, total) = reset_retry_and_import()?;
                        return Ok((
                            StatusCode::OK,
                            Json(json!({
                                "action": "retry",
                                "retried": "import",
                                "linked": linked_now,
                                "total": total,
                            })),
                        ));
                    }
                    let _ = conn.execute(
                        "UPDATE netdisk_import_status SET retry_count = 0 WHERE task_id = ?1",
                        params![task.task_id],
                    );
                    Ok((
                        StatusCode::ACCEPTED,
                        Json(json!({
                            "command_id": queue_cmd("resume")?,
                            "action": "retry",
                            "retried": "engine",
                        })),
                    ))
                }
                "import" => {
                    if task.state != BRIDGE_TASK_SETTLED {
                        return Err(ApiError::json(
                            StatusCode::CONFLICT,
                            json!({"error": "任务尚未结算，无法入库", "state": task.state}),
                        ));
                    }
                    let (linked, total) = reset_retry_and_import()?;
                    Ok((
                        StatusCode::OK,
                        Json(json!({"action": "import", "linked": linked, "total": total})),
                    ))
                }
                cmd @ ("pause" | "resume") => {
                    if task.state == BRIDGE_TASK_REMOVED {
                        return Err(ApiError::conflict("任务已移除，无法操作"));
                    }
                    Ok((
                        StatusCode::ACCEPTED,
                        Json(json!({"command_id": queue_cmd(cmd)?, "action": cmd})),
                    ))
                }
                "remove" => {
                    let Some(outcome) = remove_bridge_task(conn, &task.task_id, &body.link_ids)?
                    else {
                        return Err(ApiError::not_found("job not found"));
                    };
                    let status = if outcome.command_id.is_some() {
                        StatusCode::ACCEPTED
                    } else {
                        StatusCode::OK
                    };
                    Ok((
                        status,
                        Json(json!({
                            "command_id": outcome.command_id.unwrap_or_default(),
                            "action": "remove",
                            "state": outcome.state,
                        })),
                    ))
                }
                _ => unreachable!(),
            }
        })
        .await
}

#[derive(Deserialize)]
struct PairingQuery {
    scope: Option<String>,
    day: String,
    #[serde(
        default,
        deserialize_with = "gallery_accel::route_params::deserialize_bool_lenient"
    )]
    range_incomplete: Option<bool>,
}

#[derive(Deserialize)]
struct GroupIndexBody {
    artist_id: Option<i64>,
    limit: Option<i64>,
}

fn pawchive_index_groups(conn: &rusqlite::Connection, body: GroupIndexBody) -> ApiResult<Value> {
    let limit = body.limit.unwrap_or(20).clamp(1, MAX_ITEM_PAGE_LIMIT);
    ensure_content_group_schema(conn)?;
    let artists: Vec<(i64, String)> = match body.artist_id {
        Some(artist_id) => {
            let row = conn
                .query_row(
                    "SELECT id, path FROM artists WHERE id = ?1",
                    params![artist_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            vec![row.ok_or_else(|| ApiError::not_found("artist not found"))?]
        }
        None => {
            let mut stmt = conn.prepare("SELECT id, path FROM artists ORDER BY id ASC LIMIT ?1")?;
            let rows = stmt
                .query_map(params![limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        }
    };
    let mut applied = Vec::new();
    for (artist_id, artist_root) in artists {
        let scope = format!("artist:{artist_id}");
        let result = group_index_entries(conn, artist_id)?;
        let report = apply_grouping(conn, &scope, &artist_root, &result)?;
        applied.push(json!({
            "artist_id": artist_id,
            "artist_root": artist_root,
            "groups": result.groups.len(),
            "created": report.created,
            "updated": report.updated,
            "unchanged": report.unchanged,
            "gone": report.gone,
            "conflicts": result.conflicts.len(),
            "empty_roots": result.empty_roots.len(),
            "unreadable": result.unreadable.len(),
        }));
    }
    Ok(json!({"applied": applied}))
}

#[derive(Deserialize)]
struct PawchiveSelectionBody {
    request_id: String,
    #[serde(default)]
    post_ids: Vec<i64>,
    #[serde(default)]
    file_ids: Vec<i64>,
    subscription_id: Option<i64>,
    filter: Option<PostListFilter>,
}

fn resolve_selection_post_ids(
    body: &PawchiveSelectionBody,
    conn: &rusqlite::Connection,
) -> ApiResult<(Vec<i64>, bool)> {
    match (&body.filter, body.post_ids.is_empty()) {
        (Some(_), false) => Err(ApiError::bad_request(
            "post_ids and filter are mutually exclusive",
        )),
        (Some(filter), true) => Ok(list_filtered_post_ids(
            conn,
            body.subscription_id,
            filter,
            PAWCHIVE_FILTER_SELECTION_MAX_POSTS,
        )?),
        (None, _) => Ok((body.post_ids.clone(), false)),
    }
}

fn pawchive_selection_preview(
    conn: &rusqlite::Connection,
    body: PawchiveSelectionBody,
) -> ApiResult<Value> {
    let settings = get_pawchive_settings(conn)?;
    let (mut post_ids, truncated) = resolve_selection_post_ids(&body, conn)?;
    post_ids.sort();
    post_ids.dedup();
    let (mut plans, mut missing) = (Vec::new(), Vec::new());
    for &post_id in &post_ids {
        match plan_manual_post(conn, post_id, &settings)? {
            Some(plan) => plans.push(plan),
            None => missing.push(post_id),
        }
    }
    if !missing.is_empty() {
        return Err(ApiError::json(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "unknown posts", "unknown_posts": missing}),
        ));
    }
    let resources: usize = plans.iter().map(|plan| plan.resources.len()).sum();
    let has_links_sql = gallery_accel::pawchive::has_external_links_sql("kemono_posts");
    let mut external_posts = Vec::new();
    for chunk in post_ids.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id FROM kemono_posts
             WHERE id IN ({placeholders}) AND {has_links_sql} = 1
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            r.get::<_, i64>(0)
        })? {
            external_posts.push(row?);
        }
    }
    Ok(json!({
        "posts": plans.len(),
        "resources": resources,
        "no_direct_resources": plans.iter().filter(|p| p.no_direct_resources).map(|p| p.post_id).collect::<Vec<_>>(),
        "external_posts": external_posts,
        "unknown_posts": Vec::<i64>::new(),
        "truncated": truncated,
        "plans": plans,
    }))
}

fn pawchive_create_selection(
    conn: &rusqlite::Connection,
    body: PawchiveSelectionBody,
) -> ApiResult<Value> {
    let settings = get_pawchive_settings(conn)?;
    let (post_ids, truncated) = resolve_selection_post_ids(&body, conn)?;
    let outcome = record_selection(conn, &body.request_id, &post_ids, &body.file_ids, &settings)?;
    Ok(json!({
        "selection_id": outcome.selection_id,
        "request_id": outcome.request_id,
        "reused": outcome.reused,
        "posts": outcome.posts,
        "resources": outcome.resources,
        "expires_at": outcome.expires_at,
        "unknown_posts": Vec::<i64>::new(),
        "matched": post_ids.len(),
        "truncated": truncated,
    }))
}

async fn api_pawchive_create_attempt(
    State(state): State<AppState>,
    Json(body): Json<PawchiveAttemptBody>,
) -> ApiResult {
    let outcome = state
        .spawn_blocking_write(move |conn| {
            Ok(create_attempt(
                conn,
                body.request_id.as_deref().unwrap_or(""),
                &body.selection_id,
            )?)
        })
        .await?;
    spawn_pawchive_attempt(&state, outcome.attempt_id.clone());
    Ok(Json(json!({
        "attempt_id": outcome.attempt_id,
        "selection_id": outcome.selection_id,
        "request_id": outcome.request_id,
        "posts": outcome.posts,
        "resources": outcome.resources,
        "started": true,
    })))
}

fn parse_normalized_json_links(raw_json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw_json)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn fail_wedged_pawchive_attempt(pool: &Arc<DbPool>, attempt_id: &str, reason: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    let conn = match pool.get() {
        Ok(conn) => conn,
        Err(pool_err) => {
            log_error!(
                "pawchive manual attempt {attempt_id} cleanup could not open db: {pool_err}"
            );
            return;
        }
    };
    if let Err(db_err) = conn.execute(
        "UPDATE pawchive_attempts
         SET state = 'failed', updated_at = ?1
         WHERE attempt_id = ?2 AND state IN ('queued', 'running')",
        params![now, attempt_id],
    ) {
        log_error!("pawchive manual attempt {attempt_id} cleanup failed (attempts): {db_err}");
    }
    if let Err(db_err) = conn.execute(
        "UPDATE pawchive_attempt_posts
         SET state = CASE WHEN state = 'running' THEN 'failed' ELSE state END,
             error = CASE WHEN error = '' THEN ?1 ELSE error END,
             updated_at = ?2
         WHERE attempt_id = ?3 AND state IN ('queued', 'running')",
        params![reason, now, attempt_id],
    ) {
        log_error!("pawchive manual attempt {attempt_id} cleanup failed (posts): {db_err}");
    }
}

fn spawn_pawchive_attempt(state: &AppState, attempt_id: String) {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::spawn(async move {
        let err_reason = match pawchive_http_client() {
            Ok(client) => run_manual_attempt(&pool, &client, &roots, &attempt_id)
                .await
                .err()
                .map(|e| e.to_string()),
            Err(err) => Some(format!("pawchive http client init failed: {err}")),
        };
        if let Some(reason) = err_reason {
            log_error!("pawchive manual attempt {attempt_id} failed: {reason}");
            let _ = tokio::task::spawn_blocking(move || {
                fail_wedged_pawchive_attempt(&pool, &attempt_id, &reason);
            })
            .await;
        }
    });
}

fn pawchive_list_post_files(conn: &rusqlite::Connection, id: i64) -> ApiResult<Value> {
    const SQL_WITH_EVIDENCE: &str =
        "SELECT id, file_name, file_type, status, COALESCE(expected_length, 0),
                COALESCE(error_message, ''), COALESCE(target_path, ''),
                COALESCE(evidence_item_id IS NOT NULL, 0)
         FROM kemono_files WHERE post_id = ?1 ORDER BY id ASC";
    const SQL_WITHOUT_EVIDENCE: &str =
        "SELECT id, file_name, file_type, status, COALESCE(expected_length, 0),
                COALESCE(error_message, ''), COALESCE(target_path, ''), 0
         FROM kemono_files WHERE post_id = ?1 ORDER BY id ASC";
    let mut stmt = match conn.prepare_cached(SQL_WITH_EVIDENCE) {
        Ok(stmt) => stmt,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such column") => {
            conn.prepare_cached(SQL_WITHOUT_EVIDENCE)?
        }
        Err(error) => return Err(ApiError::from(error)),
    };
    let files: Vec<Value> = stmt
        .query_map(params![id], |row| {
            Ok(json!({
                "file_id": row.get::<_, i64>(0)?,
                "file_name": row.get::<_, String>(1)?,
                "file_type": row.get::<_, String>(2)?,
                "status": row.get::<_, String>(3)?,
                "expected_length": row.get::<_, i64>(4)?,
                "error": row.get::<_, String>(5)?,
                "target_path": row.get::<_, String>(6)?,
                "has_evidence": row.get::<_, i64>(7)? > 0,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"files": files}))
}

async fn api_pawchive_file_retry(
    State(state): State<AppState>,
    Path((post_id, file_id)): Path<(i64, i64)>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let outcome = state
        .spawn_blocking_write(move |conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT status, COALESCE(claimed_by, '') FROM kemono_files
                     WHERE id = ?1 AND post_id = ?2",
                    params![file_id, post_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((status, claimed_by)) = row else {
                return Err(ApiError::not_found("file not found for this post"));
            };
            if !claimed_by.is_empty() || status == "downloading" {
                return Err(ApiError::json(
                    StatusCode::CONFLICT,
                    json!({
                        "error": "该文件正由一次下载持有，请先停止该任务",
                        "status": status,
                    }),
                ));
            }
            let settings = get_pawchive_settings(conn)?;
            let request_id = format!(
                "retry-{post_id}-{file_id}-{}",
                uuid::Uuid::new_v4().simple()
            );
            let selection = record_selection(conn, &request_id, &[post_id], &[file_id], &settings)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            create_attempt(conn, &request_id, &selection.selection_id)
                .map_err(|e| ApiError::conflict(e.to_string()))
        })
        .await?;
    spawn_pawchive_attempt(&state, outcome.attempt_id.clone());
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "attempt_id": outcome.attempt_id,
            "selection_id": outcome.selection_id,
            "post_id": post_id,
            "file_id": file_id,
            "started": true,
        })),
    ))
}

async fn api_pawchive_post_import(
    State(state): State<AppState>,
    Path(post_id): Path<i64>,
) -> ApiResult {
    let scan = Arc::clone(&state.scan);
    state
        .spawn_blocking_write_json_roots(move |conn, roots| {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kemono_posts WHERE id=?1)",
                [post_id],
                |r| r.get(0),
            )?;
            if !exists {
                return Err(ApiError::not_found("post not found"));
            }
            gallery_accel::pawchive_import::import_post(conn, post_id, roots, &scan, false)?;
            let (linked, total) = post_evidence_state(conn, post_id)?;
            Ok(json!({"post_id": post_id, "linked": linked, "total": total}))
        })
        .await
}

#[derive(Deserialize)]
struct PawchiveAttemptBody {
    selection_id: String,
    #[serde(default)]
    request_id: Option<String>,
}

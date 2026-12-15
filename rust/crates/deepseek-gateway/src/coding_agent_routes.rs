//! Native Durable Coding Agent HTTP + SSE routes for `deepseek-gateway` (ADR-0051).
//!
//! Exposes `/api/coding/*` directly from the gateway backed by `CodingSessionStore`
//! (`.agent-runs/coding/`) and optional `deepseek-worker` `SandboxWorker` gRPC probe,
//! so the React shell, IDE extensions, and headless operators share one durable event log.

use std::convert::Infallible;
use std::path::PathBuf;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use deepseek_policy::coding_agent::{CodingEvent, CodingSessionStore};
use deepseek_protocol::generated::deepseek::action::v1::{
    ProbeSandboxCapabilitiesRequest, sandbox_worker_client::SandboxWorkerClient,
};
use deepseek_protocol::generated::deepseek::common::v1::ActionFence;
use serde::Deserialize;
use serde_json::json;

#[derive(Clone)]
pub struct CodingRoutesState {
    store_root: Option<PathBuf>,
    worker_addr: Option<String>,
}

impl CodingRoutesState {
    pub fn from_env() -> Self {
        let worker_addr = std::env::var("DEEPSEEK_WORKER_ADDR")
            .ok()
            .filter(|v| !v.trim().is_empty());
        Self {
            store_root: None,
            worker_addr,
        }
    }

    pub fn with_workspace_root(workspace_root: PathBuf) -> Self {
        Self {
            store_root: Some(workspace_root),
            worker_addr: None,
        }
    }

    fn store(&self) -> CodingSessionStore {
        let root = self.store_root.clone().unwrap_or_else(|| {
            std::env::var_os("DEEPSEEK_INFRA_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        });
        CodingSessionStore::new(root)
    }
}

pub fn router() -> Router {
    router_with_state(CodingRoutesState::from_env())
}

pub fn router_with_state(state: CodingRoutesState) -> Router {
    Router::new()
        .route("/api/coding/sandbox/probe", get(api_coding_sandbox_probe))
        .route(
            "/api/coding/sessions",
            get(api_coding_list_sessions).post(api_coding_create_session),
        )
        .route("/api/coding/sessions/:run_id", get(api_coding_get_session))
        .route(
            "/api/coding/sessions/:run_id/events",
            get(api_coding_stream_events),
        )
        .route(
            "/api/coding/sessions/:run_id/approve",
            post(api_coding_approve_session),
        )
        .route(
            "/api/coding/sessions/:run_id/reconcile",
            post(api_coding_reconcile_session),
        )
        .route(
            "/api/coding/sessions/:run_id/cancel",
            post(api_coding_cancel_session),
        )
        .route(
            "/api/coding/sessions/:run_id/trace",
            get(api_coding_get_trace),
        )
        .with_state(state)
}

async fn api_coding_sandbox_probe(State(state): State<CodingRoutesState>) -> Response {
    if let Some(addr) = &state.worker_addr {
        if let Ok(mut client) = SandboxWorkerClient::connect(addr.clone()).await {
            let req = ProbeSandboxCapabilitiesRequest {
                fence: Some(ActionFence {
                    action_id: "gateway-sandbox-probe".to_string(),
                    execution_epoch: 1,
                }),
            };
            if let Ok(resp) = client.probe_capabilities(req).await {
                let inner = resp.into_inner();
                let backends: Vec<serde_json::Value> = inner
                    .backends
                    .into_iter()
                    .map(|b| {
                        json!({
                            "backend": b.backend,
                            "available": b.available,
                            "filesystemIsolated": b.filesystem_isolated,
                            "networkIsolated": b.network_isolated,
                            "processTreeIsolated": b.process_tree_isolated,
                            "detail": b.detail,
                        })
                    })
                    .collect();
                return (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "source": "worker_grpc",
                        "hostOs": inner.host_os,
                        "hostArch": inner.host_arch,
                        "recommendedBackend": inner.recommended_backend,
                        "landlockAbi": inner.landlock_abi,
                        "seccompAvailable": inner.seccomp_available,
                        "usernsAvailable": inner.userns_available,
                        "backends": backends,
                    })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "source": "gateway_local_summary",
            "hostOs": std::env::consts::OS,
            "hostArch": std::env::consts::ARCH,
            "workerConnected": false,
        })),
    )
        .into_response()
}

async fn api_coding_list_sessions(State(state): State<CodingRoutesState>) -> Response {
    match state.store().list_runs() {
        Ok(sessions) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "sessions": sessions })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err, "code": "internal" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateCodingSessionPayload {
    run_id: String,
    #[serde(default)]
    session_id: String,
    prompt: String,
    #[serde(default)]
    workspace_root: String,
}

async fn api_coding_create_session(
    State(state): State<CodingRoutesState>,
    Json(payload): Json<CreateCodingSessionPayload>,
) -> Response {
    let session_id = if payload.session_id.trim().is_empty() {
        format!("sess_{}", payload.run_id)
    } else {
        payload.session_id
    };
    let workspace = if payload.workspace_root.trim().is_empty() {
        state
            .store()
            .root()
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string())
    } else {
        payload.workspace_root
    };
    match state
        .store()
        .create_run(&payload.run_id, &session_id, &payload.prompt, &workspace)
    {
        Ok(session) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "session": session })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err, "code": "invalid_payload" })),
        )
            .into_response(),
    }
}

async fn api_coding_get_session(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
) -> Response {
    match state.store().load_state(&run_id) {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "session": session })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": err, "code": "not_found" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsQuery {
    #[serde(default)]
    after_seq: u64,
}

async fn api_coding_stream_events(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let Ok((events, _)) = state.store().load_events(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let items: Vec<Result<Event, Infallible>> = events
        .into_iter()
        .filter(|ev| ev.seq > query.after_seq)
        .map(|ev| {
            let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
            Ok(Event::default()
                .id(ev.seq.to_string())
                .event(ev.event_type)
                .data(data))
        })
        .collect();
    Sse::new(futures_util::stream::iter(items)).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApproveCodingPayload {
    approved: bool,
    #[serde(default = "default_operator")]
    actor: String,
}

fn default_operator() -> String {
    "operator".to_string()
}

async fn api_coding_approve_session(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
    Json(payload): Json<ApproveCodingPayload>,
) -> Response {
    let store = state.store();
    let Ok(current) = store.load_state(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let Some(pending) = current.pending_approval.clone() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "no pending approval on coding run", "code": "approval_conflict" })),
        )
            .into_response();
    };
    match store.append_event(CodingEvent::new(
        current.last_seq + 1,
        &current.run_id,
        &current.session_id,
        pending.action_id,
        current.execution_epoch,
        Some(pending.tool_call_id),
        "approval.resolved",
        json!({
            "approvalId": pending.approval_id,
            "approved": payload.approved,
            "actor": payload.actor,
        }),
    )) {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "session": session })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": err, "code": "approval_conflict" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReconcileCodingPayload {
    tool_call_id: String,
    succeeded: bool,
    #[serde(default = "default_operator")]
    actor: String,
    #[serde(default)]
    summary: String,
}

async fn api_coding_reconcile_session(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
    Json(payload): Json<ReconcileCodingPayload>,
) -> Response {
    let store = state.store();
    let Ok(current) = store.load_state(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let Some(rec) = current.tools.get(&payload.tool_call_id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "tool_call_id not found", "code": "not_found" })),
        )
            .into_response();
    };
    if rec.status != "effect_unknown" {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "tool call is not in effect_unknown state", "code": "reconcile_conflict" })),
        )
            .into_response();
    }
    let outcome = if payload.succeeded {
        "succeeded"
    } else {
        "failed"
    };
    match store.append_event(CodingEvent::new(
        current.last_seq + 1,
        &current.run_id,
        &current.session_id,
        rec.action_id,
        rec.execution_epoch.saturating_add(1),
        Some(payload.tool_call_id),
        "tool.effect_reconciled",
        json!({
            "outcome": outcome,
            "actor": payload.actor,
            "summary": payload.summary,
        }),
    )) {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "session": session })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": err, "code": "reconcile_conflict" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelCodingPayload {
    #[serde(default)]
    reason: String,
}

async fn api_coding_cancel_session(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
    payload: Option<Json<CancelCodingPayload>>,
) -> Response {
    let store = state.store();
    let Ok(current) = store.load_state(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    if current.status.is_terminal() {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "session": current })),
        )
            .into_response();
    }
    let reason = payload
        .map(|p| p.0.reason)
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(|| "cancelled_via_gateway".to_string());
    match store.append_event(CodingEvent::new(
        current.last_seq + 1,
        &current.run_id,
        &current.session_id,
        current.active_action_id,
        current.execution_epoch,
        None,
        "run.cancelled",
        json!({ "reason": reason }),
    )) {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "session": session })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": err, "code": "cancel_conflict" })),
        )
            .into_response(),
    }
}

async fn api_coding_get_trace(
    State(state): State<CodingRoutesState>,
    Path(run_id): Path<String>,
) -> Response {
    let store = state.store();
    let Ok(session) = store.load_state(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let Ok((events, _)) = store.load_events(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("coding events not found: {run_id}"), "code": "not_found" })),
        )
            .into_response();
    };
    let trace = session.project_trace_timeline(&events);
    (StatusCode::OK, Json(json!({ "ok": true, "trace": trace }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    #[tokio::test]
    async fn gateway_coding_routes_create_stream_cancel_and_project_trace() {
        let dir = tempfile::tempdir().unwrap();
        let app = router_with_state(CodingRoutesState::with_workspace_root(
            dir.path().to_path_buf(),
        ));

        let create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/coding/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"runId":"gw_run_1","prompt":"refactor parser"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create.status(), StatusCode::CREATED);

        let cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/coding/sessions/gw_run_1/cancel")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"reason":"operator_stop"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancel.status(), StatusCode::OK);

        let sse = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/coding/sessions/gw_run_1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let sse_text = String::from_utf8(
            axum::body::to_bytes(sse.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(sse_text.contains("event: run.created"));
        assert!(sse_text.contains("event: run.cancelled"));

        let trace = app
            .oneshot(
                Request::builder()
                    .uri("/api/coding/sessions/gw_run_1/trace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trace.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(trace.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["trace"]["eventCount"], 2);
        assert_eq!(body["trace"]["status"], "cancelled");
    }
}

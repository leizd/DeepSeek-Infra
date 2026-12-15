//! Headless Coding Agent HTTP + SSE Daemon (ADR-0051).
//!
//! Exposes durable coding sessions, live SSE event streaming, asynchronous approval,
//! `EFFECT_UNKNOWN` reconciliation, cancellation, Trace replay, and host sandbox probing
//! over loopback HTTP using `deepseek_gateway::axum`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use deepseek_gateway::axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::coding_agent::{CodingAgentRuntime, PlannerStep, ScriptedPlanner};

#[derive(Clone)]
pub struct CodingDaemonState {
    runtime: Arc<CodingAgentRuntime>,
}

impl CodingDaemonState {
    pub fn new(runtime: Arc<CodingAgentRuntime>) -> Self {
        Self { runtime }
    }
}

pub fn build_daemon_router(runtime: Arc<CodingAgentRuntime>) -> Router {
    let state = CodingDaemonState::new(runtime);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/coding/sandbox/probe", get(sandbox_probe))
        .route(
            "/api/coding/sessions",
            get(list_sessions).post(create_session),
        )
        .route("/api/coding/sessions/:run_id", get(get_session))
        .route("/api/coding/sessions/:run_id/events", get(stream_events))
        .route(
            "/api/coding/sessions/:run_id/approve",
            post(approve_session),
        )
        .route(
            "/api/coding/sessions/:run_id/reconcile",
            post(reconcile_session),
        )
        .route("/api/coding/sessions/:run_id/cancel", post(cancel_session))
        .route("/api/coding/sessions/:run_id/trace", get(get_trace))
        .with_state(state)
}

pub async fn serve_daemon(
    runtime: Arc<CodingAgentRuntime>,
    listen: SocketAddr,
    allow_non_loopback: bool,
) -> Result<(), String> {
    if !allow_non_loopback && !listen.ip().is_loopback() {
        return Err(format!(
            "refusing to bind coding daemon to non-loopback address {listen} without --allow-non-loopback"
        ));
    }
    let app = build_daemon_router(runtime);
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|err| format!("bind coding daemon on {listen} failed: {err}"))?;
    deepseek_gateway::axum::serve(listener, app)
        .await
        .map_err(|err| format!("coding daemon serve error: {err}"))
}

async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "service": "deepseek-coding-daemon",
            "runtime": "rust",
        })),
    )
}

async fn sandbox_probe(State(state): State<CodingDaemonState>) -> impl IntoResponse {
    let report = state.runtime.sandbox().probe();
    (StatusCode::OK, Json(json!({ "ok": true, "probe": report })))
}

async fn list_sessions(State(state): State<CodingDaemonState>) -> Response {
    match state.runtime.store().list_runs() {
        Ok(runs) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "sessions": runs })),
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
struct CreateSessionPayload {
    run_id: String,
    #[serde(default)]
    session_id: String,
    prompt: String,
    #[serde(default)]
    steps: Option<Vec<PlannerStep>>,
}

async fn create_session(
    State(state): State<CodingDaemonState>,
    Json(payload): Json<CreateSessionPayload>,
) -> Response {
    let session_id = if payload.session_id.trim().is_empty() {
        format!("sess_{}", payload.run_id)
    } else {
        payload.session_id
    };
    let steps = payload.steps.unwrap_or_else(|| {
        vec![PlannerStep::FinalAnswer {
            output: format!("Queued prompt: {}", payload.prompt),
        }]
    });
    let planner = ScriptedPlanner::new(steps);
    match state
        .runtime
        .start_run(&payload.run_id, &session_id, &payload.prompt, &planner)
        .await
    {
        Ok(run) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "session": run })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err, "code": "invalid_payload" })),
        )
            .into_response(),
    }
}

async fn get_session(
    State(state): State<CodingDaemonState>,
    Path(run_id): Path<String>,
) -> Response {
    match state.runtime.store().load_state(&run_id) {
        Ok(run) => (StatusCode::OK, Json(json!({ "ok": true, "session": run }))).into_response(),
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

async fn stream_events(
    State(state): State<CodingDaemonState>,
    Path(run_id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let Ok((events, _)) = state.runtime.store().load_events(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let filtered: Vec<Result<Event, Infallible>> = events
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
    Sse::new(futures_util::stream::iter(filtered)).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovePayload {
    approved: bool,
    #[serde(default = "default_actor")]
    actor: String,
}

fn default_actor() -> String {
    "operator".to_string()
}

async fn approve_session(
    State(state): State<CodingDaemonState>,
    Path(run_id): Path<String>,
    Json(payload): Json<ApprovePayload>,
) -> Response {
    match state
        .runtime
        .approve_pending(&run_id, payload.approved, &payload.actor)
    {
        Ok(run) => (StatusCode::OK, Json(json!({ "ok": true, "session": run }))).into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": err, "code": "approval_conflict" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReconcilePayload {
    tool_call_id: String,
    succeeded: bool,
    #[serde(default = "default_actor")]
    actor: String,
    #[serde(default)]
    summary: String,
}

async fn reconcile_session(
    State(state): State<CodingDaemonState>,
    Path(run_id): Path<String>,
    Json(payload): Json<ReconcilePayload>,
) -> Response {
    match state.runtime.reconcile_effect_unknown(
        &run_id,
        &payload.tool_call_id,
        payload.succeeded,
        &payload.actor,
        &payload.summary,
    ) {
        Ok(run) => (StatusCode::OK, Json(json!({ "ok": true, "session": run }))).into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": err, "code": "reconcile_conflict" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelPayload {
    #[serde(default)]
    reason: String,
}

async fn cancel_session(
    State(state): State<CodingDaemonState>,
    Path(run_id): Path<String>,
    payload: Option<Json<CancelPayload>>,
) -> Response {
    let reason = payload
        .map(|p| p.0.reason)
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(|| "cancelled_via_daemon".to_string());
    match state.runtime.cancel_run(&run_id, &reason).await {
        Ok(run) => (StatusCode::OK, Json(json!({ "ok": true, "session": run }))).into_response(),
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": err, "code": "not_found" })),
        )
            .into_response(),
    }
}

async fn get_trace(State(state): State<CodingDaemonState>, Path(run_id): Path<String>) -> Response {
    let Ok(run) = state.runtime.store().load_state(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": format!("coding run not found: {run_id}"), "code": "not_found" }),
            ),
        )
            .into_response();
    };
    let Ok((events, _)) = state.runtime.store().load_events(&run_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("coding run events not found: {run_id}"), "code": "not_found" })),
        )
            .into_response();
    };
    let trace: Value = run.project_trace_timeline(&events);
    (StatusCode::OK, Json(json!({ "ok": true, "trace": trace }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding_agent::CodingAgentConfig;
    use deepseek_gateway::axum::body::Body;
    use deepseek_gateway::axum::http::Request;
    use deepseek_gateway::tower::ServiceExt;

    #[tokio::test]
    async fn daemon_serves_sessions_sse_events_trace_and_probe() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = CodingAgentConfig::for_workspace(dir.path().to_path_buf());
        let runtime = Arc::new(CodingAgentRuntime::open(cfg).unwrap());
        let app = build_daemon_router(runtime);

        let probe_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/coding/sandbox/probe")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe_resp.status(), StatusCode::OK);

        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/coding/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"runId":"run_daemon_1","prompt":"hello daemon"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);

        let sse_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/coding/sessions/run_daemon_1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let sse_body = deepseek_gateway::axum::body::to_bytes(sse_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let sse_text = String::from_utf8_lossy(&sse_body);
        assert!(sse_text.contains("event: run.created"));
        assert!(sse_text.contains("event: run.completed"));

        let trace_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/coding/sessions/run_daemon_1/trace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trace_resp.status(), StatusCode::OK);
    }
}

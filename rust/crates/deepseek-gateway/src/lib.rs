use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, io, path::Path as FsPath};

use deepseek_policy::app_error::AppError;
use deepseek_policy::core_utils::{SystemClock, latest_user_query, python_truthy};
use deepseek_policy::memory;
use deepseek_policy::model_router::ModelRouterSettings;
use deepseek_policy::request_messages::validate_request_messages;

pub use axum;
pub use bytes;
pub use reqwest;
pub use tower;

mod a2a_client;
pub mod a2a_control;
pub mod a2a_hub;
pub mod a2a_runner;
pub mod a2a_stream;
mod a2a_wire;
mod agent_credential_client;
mod agent_run_routes;
mod artifact_preview_routes;
pub mod assembly_env;
mod auth;
mod auth_logout_route;
mod authority_retention_routes;
mod automation_definition_routes;
mod automation_root_routes;
mod automation_run_routes;
mod automation_template_routes;
pub mod background_workers;
mod backup_archive_routes;
pub mod backup_capacity_routes;
pub mod backup_catalog_routes;
pub mod backup_catalog_write_routes;
pub mod backup_commit;
mod backup_continuity_routes;
mod backup_dr_audit_routes;
pub mod backup_dr_drill_exec_routes;
mod backup_dr_failover_routes;
mod backup_dr_plan_routes;
mod backup_dr_slo_routes;
mod backup_dr_status_routes;
mod backup_drain_routes;
mod backup_drill_routes;
pub mod backup_mirror_routes;
mod backup_policy_routes;
pub mod backup_policy_run_routes;
mod backup_rebalance_routes;
mod backup_recovery_identity_routes;
pub mod backup_remote_restore_routes;
mod backup_replication_routes;
mod backup_restore_read_routes;
pub mod backup_restore_tx_routes;
mod backup_restore_write_routes;
pub mod backup_retention_routes;
mod backup_retirement_routes;
mod backup_run_routes;
pub mod backup_secret_slots;
mod backup_target_routes;
pub mod backup_target_store;
pub mod browser_engine_client;
mod chat_cascade;
pub mod chat_execution;
mod chat_multi_agent;
pub mod chat_ndjson;
pub mod chat_stream;
mod chat_telemetry;
pub mod chat_tool_loop;
pub mod coding_agent_routes;
mod compress_context_route;
pub mod computer_use_routes;
mod control_proxy;
pub mod control_rpc_client;
mod conversation_search;
pub mod data_routes;
pub mod download_route;
mod download_save_route;
mod edge_action_routes;
mod edge_status_routes;
mod embeddings_route;
pub mod eval_dashboard_routes;
mod external_mcp_routes;
pub mod federation_topology_routes;
pub mod fetch_provider;
mod fetch_url_route;
pub mod file_reader_route;
pub mod file_source_route;
pub mod file_text_route;
mod gateway_resiliency;
pub mod local_clock;
mod mcp_elicitation;
mod mcp_http;
pub mod mcp_hub;
mod mcp_log_summary;
mod mcp_oauth;
mod mcp_status_routes;
mod media_segment_routes;
pub mod native_chat;
mod native_embeddings;
mod native_llama;
mod native_rag;
pub mod observability;
pub mod openai_facade;
pub mod policy_routes;
pub mod project_files_route;
pub mod project_routes;
mod provider_gateway;
mod provider_protocol;
mod rag_action_routes;
pub mod request_assembly;
pub mod request_preparation;
mod resilience_action_exec;
mod resilience_advisory_routes;
pub mod resilience_federation_routes;
mod resilience_plan_routes;
mod resilience_read_routes;
mod resilience_state_support;
mod resilience_wave_routes;
mod resilience_whatif_routes;
mod responses_route;
mod route_support;
mod rust_status_routes;
mod scheduler_routes;
pub mod search_provider;
mod semantic_cache;
mod semantic_cache_routes;
mod share_target_routes;
mod skills_routes;
mod workspace_backup_routes;
mod workspace_export_routes;
mod workspace_home_routes;
mod workspace_provenance_routes;
/// The Skill actions the oracle serves and this edge does not, kept reachable so the route test can
/// assert that the action it pins as "refused by name" is still on this list — otherwise
/// implementing that action would silently change what the assertion means.
pub use skills_routes::ACTION_NOT_MIGRATED;
pub mod static_files;
pub mod title_route;
pub mod tool_rounds;
mod trace_routes;
mod trace_writer;
mod transfer_budget_routes;

pub fn gateway_version() -> &'static str {
    // Root VERSION is the release the public routes already advertised.
    include_str!("../../../../VERSION").trim()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthzResponse {
    pub ok: bool,
    pub service: String,
    /// Preserved public liveness fields. `status` is the probe contract the
    /// React shell and deployment checks already read.
    pub status: String,
    pub version: String,
    pub runtime: String,
    pub provider: String,
    pub auth_enabled: bool,
}

pub fn create_app() -> Router {
    apply_gateway_layers(create_routes())
}

fn create_routes() -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(observability::metrics))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/responses", post(responses_route::post))
        .route("/v1/embeddings", post(embeddings_route::post_embeddings))
        .route("/v1/rerank", post(embeddings_route::post_rerank))
        .route("/api/providers/status", get(api_providers_status))
        .route("/gateway/request/prepare", post(gateway_request_prepare))
        .route(
            "/mcp",
            post(mcp_http::post_route)
                .get(mcp_http::get)
                .delete(mcp_http::delete),
        )
        .route(mcp_oauth::METADATA_PATH, get(mcp_oauth::metadata))
        .route(mcp_oauth::ROOT_METADATA_PATH, get(mcp_oauth::metadata))
        .route("/mcp/request/prepare", post(mcp_protocol_prepare))
        .route("/.well-known/agent-card.json", get(agent_card))
        .route("/.well-known/agent.json", get(agent_card))
        .route("/a2a", post(a2a_rpc))
        .route("/a2a/agents", get(a2a_agents))
        .route(
            "/a2a/agents/:agent_id",
            post(a2a_agent_rpc).get(a2a_agent_card),
        )
        .route(
            "/a2a/agents/:agent_id/.well-known/agent-card.json",
            get(a2a_agent_card),
        )
        .route("/api/tool-policy", get(policy_routes::api_tool_policy))
        .route("/api/budget", get(policy_routes::api_budget))
        .route("/api/rag/status", get(policy_routes::api_rag_status))
        .route("/api/taint", get(policy_routes::api_taint))
        .route(
            "/api/title",
            post(title_route::api_title).with_state(title_route::TitleRouteState::from_env()),
        )
        .route(
            "/api/conversations/search",
            post(conversation_search::api_conversation_search),
        )
        .route(
            "/api/download",
            get(download_route::api_download)
                .with_state(download_route::DownloadRouteState::from_env()),
        )
        .route(
            "/api/chat",
            post(chat_ndjson::api_chat).with_state(chat_ndjson::ChatNdjsonState::from_env()),
        )
        .route(
            "/api/file-source",
            get(file_source_route::api_file_source)
                .with_state(file_source_route::FileSourceRouteState::from_env()),
        )
        .route(
            "/api/file-reader",
            post(file_reader_route::api_file_reader)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-chunk",
            post(file_reader_route::api_file_chunk)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-page-text",
            post(file_reader_route::api_file_page_text)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-page-search",
            get(file_reader_route::api_file_page_search)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-page-image",
            get(file_reader_route::api_file_page_image)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-page-layout",
            get(file_reader_route::api_file_page_layout)
                .with_state(file_reader_route::FileReaderRouteState::from_env()),
        )
        .route(
            "/api/file-text",
            post(file_text_route::api_file_text)
                .with_state(file_text_route::FileTextRouteState::from_env()),
        )
        .route(
            "/api/project-files",
            post(project_files_route::api_project_files),
        )
        .route(
            "/api/gateway/status",
            get(policy_routes::api_gateway_status),
        )
        .route("/api/config", get(api_config))
        // Data-plane routes the frontend calls, served natively ahead of the Go
        // `/api/*` catch-all. Registered here rather than in the proxy because
        // the store's authoritative writer is Rust, not Go.
        .merge(data_routes::router())
        .merge(project_routes::router())
        .merge(workspace_backup_routes::router())
        .merge(workspace_home_routes::router())
        .merge(skills_routes::router())
        .merge(backup_mirror_routes::router())
        .merge(backup_policy_routes::router())
        .merge(backup_policy_run_routes::router())
        .merge(backup_continuity_routes::router())
        .merge(backup_drain_routes::router())
        .merge(backup_rebalance_routes::router())
        .merge(backup_recovery_identity_routes::router())
        .merge(backup_retirement_routes::router())
        .merge(backup_run_routes::router())
        .merge(backup_target_routes::router())
        .merge(backup_catalog_routes::router())
        .merge(backup_catalog_write_routes::router())
        .merge(backup_retention_routes::router())
        .merge(authority_retention_routes::router())
        .merge(transfer_budget_routes::router())
        .merge(backup_replication_routes::router())
        .merge(backup_drill_routes::router())
        .merge(backup_dr_drill_exec_routes::router())
        .merge(backup_dr_slo_routes::router())
        .merge(backup_dr_status_routes::router())
        .merge(backup_dr_plan_routes::router())
        .merge(backup_dr_audit_routes::router())
        .merge(backup_dr_failover_routes::router())
        .merge(backup_remote_restore_routes::router())
        .merge(backup_restore_read_routes::router())
        .merge(backup_restore_write_routes::router())
        .merge(backup_restore_tx_routes::router())
        .merge(backup_archive_routes::router())
        .merge(automation_template_routes::router())
        .merge(automation_run_routes::router())
        .merge(automation_definition_routes::router())
        .merge(automation_root_routes::router())
        .merge(media_segment_routes::router())
        .merge(resilience_federation_routes::router())
        .merge(resilience_advisory_routes::router())
        .merge(resilience_plan_routes::router())
        .merge(resilience_read_routes::router())
        .merge(resilience_wave_routes::router())
        .merge(resilience_whatif_routes::router())
        .merge(artifact_preview_routes::router())
        .merge(workspace_export_routes::router())
        .merge(workspace_provenance_routes::router())
        .merge(agent_run_routes::router())
        .merge(scheduler_routes::router())
        .merge(rag_action_routes::router())
        .merge(edge_status_routes::router())
        .merge(edge_action_routes::router())
        .merge(rust_status_routes::router())
        .merge(fetch_url_route::router())
        .merge(auth_logout_route::router())
        .merge(trace_routes::router())
        .merge(download_save_route::router())
        .merge(mcp_status_routes::router())
        .merge(external_mcp_routes::router())
        .merge(a2a_client::router())
        .merge(semantic_cache_routes::router())
        .merge(compress_context_route::router())
        .merge(share_target_routes::router())
        .merge(backup_capacity_routes::router())
        .merge(coding_agent_routes::router())
        .merge(computer_use_routes::router())
        .merge(federation_topology_routes::router())
        .merge(eval_dashboard_routes::router())
        .route("/api/*path", any(control_proxy::proxy_api_to_go))
        // Private control handlers must not fall through to either proxy or SPA.
        .route("/internal", any(|| async { StatusCode::NOT_FOUND }))
        .route("/internal/", any(|| async { StatusCode::NOT_FOUND }))
        .route("/internal/*path", any(|| async { StatusCode::NOT_FOUND }))
        .route("/rag/query/normalize", post(rag_query_normalize))
        .route("/rag/chunks/score", post(rag_chunks_score))
        .route("/rag/vectors/rank", post(rag_vectors_rank))
        .route("/rag/vectors/rank-binary", post(rag_vectors_rank_binary))
        .route("/rag/citation/format", post(rag_citation_format))
        .route("/rag/index/validate", post(rag_index_validate))
        .route("/rag/documents/prepare", post(rag_document_prepare))
        .merge(policy_routes::router())
}

fn apply_gateway_layers(router: Router) -> Router {
    router
        .layer(DefaultBodyLimit::max(
            deepseek_policy::file_upload::MAX_UPLOAD_BYTES,
        ))
        .layer(middleware::from_fn(observability::observe_sidecar_request))
}

pub fn create_production_app(static_root: impl AsRef<FsPath>) -> io::Result<Router> {
    create_production_app_with_auth(static_root, auth::ProductionAuth::from_env())
}

fn create_production_app_with_auth(
    static_root: impl AsRef<FsPath>,
    auth_config: auth::ProductionAuth,
) -> io::Result<Router> {
    let static_files = static_files::StaticFiles::load(static_root)?;
    Ok(apply_gateway_layers(
        create_routes().fallback(move |request: axum::extract::Request| {
            let static_files = static_files.clone();
            async move { static_files.serve(request).await }
        }),
    )
    .layer(middleware::from_fn_with_state(
        auth_config,
        auth::require_production_auth,
    )))
}

fn unavailable(code: &'static str, message: &'static str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
            }
        })),
    )
}

fn a2a_interface(
    headers: &axum::http::HeaderMap,
) -> Result<(a2a_wire::Wire, String), (StatusCode, Json<serde_json::Value>)> {
    let wire = a2a_wire::Wire::from_headers(headers).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(a2a_stream::error(
                &serde_json::Value::Null,
                -32009,
                "Unsupported A2A protocol version",
            )),
        )
    })?;
    let base_url = a2a_wire::base_url().map_err(|message| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":{"code":"A2A_ORIGIN_INVALID","message":message}})),
        )
    })?;
    Ok((wire, base_url))
}

fn attach_a2a_version(mut response: Response, wire: a2a_wire::Wire) -> Response {
    response.headers_mut().insert(
        axum::http::HeaderName::from_static("a2a-version"),
        axum::http::HeaderValue::from_static(wire.version_header()),
    );
    response
}

async fn agent_card(headers: axum::http::HeaderMap) -> Response {
    agent_card_for(headers, "orchestrator").await
}

async fn a2a_agent_card(Path(agent_id): Path<String>, headers: axum::http::HeaderMap) -> Response {
    agent_card_for(headers, &agent_id).await
}

async fn agent_card_for(headers: axum::http::HeaderMap, agent_id: &str) -> Response {
    if !a2a_hub::a2a_enabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"code": "forbidden", "message": "A2A mesh is disabled"}})),
        )
            .into_response();
    }
    let (wire, base_url) = match a2a_interface(&headers) {
        Ok(result) => result,
        Err(response) => return response.into_response(),
    };
    match a2a_hub::agent_card(agent_id, &base_url) {
        Ok(card) => attach_a2a_version(Json(wire.card(card)).into_response(), wire),
        Err(message) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"code": "not_found", "message": message}})),
        )
            .into_response(),
    }
}

async fn a2a_agents(headers: axum::http::HeaderMap) -> Response {
    if !a2a_hub::a2a_enabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"code": "forbidden", "message": "A2A mesh is disabled"}})),
        )
            .into_response();
    }
    let (wire, base_url) = match a2a_interface(&headers) {
        Ok(result) => result,
        Err(response) => return response.into_response(),
    };
    let agents: Vec<_> = a2a_hub::agent_cards(&base_url)
        .into_iter()
        .map(|card| wire.card(card))
        .collect();
    attach_a2a_version(
        Json(json!({"ok": true, "agents": agents})).into_response(),
        wire,
    )
}

fn spawn_native_a2a_jobs() {
    for run in a2a_hub::take_pending() {
        tokio::spawn(async move {
            a2a_hub::execute_native(run).await;
        });
    }
}

async fn a2a_rpc(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    a2a_response(headers, body, "orchestrator").await
}

async fn a2a_agent_rpc(
    Path(agent_id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    a2a_response(headers, body, &agent_id).await
}

async fn a2a_response(headers: axum::http::HeaderMap, body: Bytes, agent_id: &str) -> Response {
    if !a2a_hub::a2a_enabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {
                "code": "forbidden", "message": "A2A mesh is disabled"
            }})),
        )
            .into_response();
    }
    let (wire, base_url) = match a2a_interface(&headers) {
        Ok(result) => result,
        Err(response) => return response.into_response(),
    };
    if a2a_control::configured() {
        return a2a_control::handle_versioned(&body, agent_id, &base_url, wire).await;
    }
    if python_is_de_authorised() || wire == a2a_wire::Wire::V1 {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": {
            "code":"NATIVE_A2A_CONTROL_NOT_CONFIGURED", "message":"Native A2A requires the Go task control service"
        }}))).into_response();
    }
    let response = match serde_json::from_slice::<Value>(&body) {
        Ok(message) if a2a_stream::is_stream_request(&message) => {
            a2a_stream::streaming_response(&message, agent_id)
        }
        _ => Json(a2a_hub::handle_a2a_bytes(&body, agent_id, &base_url)).into_response(),
    };
    spawn_native_a2a_jobs();
    attach_a2a_version(response, wire)
}

async fn gateway_request_prepare(body: Bytes) -> Json<serde_json::Value> {
    if body.len() > request_preparation::MAX_REQUEST_BYTES {
        return Json(
            request_preparation::PreparationError {
                code: "request_too_large",
                message: "request exceeds the preparation budget",
            }
            .response(),
        );
    }
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return Json(
                request_preparation::PreparationError {
                    code: "invalid_request",
                    message: "request must be valid JSON",
                }
                .response(),
            );
        }
    };
    match request_preparation::prepare_request(&value) {
        Ok(request) => Json(json!({
            "ok": true,
            "request": request,
            "diagnostics": {"runtime": "rust", "normalized": true}
        })),
        Err(error) => Json(error.response()),
    }
}

async fn mcp_protocol_prepare(body: Bytes) -> Json<serde_json::Value> {
    Json(deepseek_mcp::prepare_protocol_bytes(&body))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagQueryNormalizeRequest {
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagQueryNormalizeResponse {
    pub normalized: String,
    pub tokens: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagChunkScoreRequest {
    pub query: String,
    pub chunks: Vec<deepseek_rag::chunk::RagChunk>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagChunkScoreResponse {
    pub ranked: Vec<RagChunkScoreEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagChunkScoreEntry {
    pub id: String,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagVectorRankRequest {
    pub query: Vec<f64>,
    pub candidates: Vec<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagVectorRankResponse {
    pub index: Option<usize>,
    pub similarity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagCitationFormatRequest {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagCitationFormatResponse {
    pub citation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagIndexValidateRequest {
    pub chunks: Vec<deepseek_rag::chunk::RagChunk>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagIndexValidateResponse {
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

async fn rag_query_normalize(
    Json(req): Json<RagQueryNormalizeRequest>,
) -> Result<Json<RagQueryNormalizeResponse>, (StatusCode, Json<serde_json::Value>)> {
    match deepseek_rag::query::parse_query(&req.query) {
        Ok(query) => Ok(Json(RagQueryNormalizeResponse {
            normalized: query.normalized,
            tokens: query.tokens,
        })),
        Err(err) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )),
    }
}

async fn rag_chunks_score(
    Json(req): Json<RagChunkScoreRequest>,
) -> Result<Json<RagChunkScoreResponse>, (StatusCode, Json<serde_json::Value>)> {
    let query = match deepseek_rag::query::parse_query(&req.query) {
        Ok(q) => q,
        Err(err) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            ));
        }
    };
    let ranked = deepseek_rag::score::rank_chunks(&query, &req.chunks);
    Ok(Json(RagChunkScoreResponse {
        ranked: ranked
            .into_iter()
            .map(|(id, score)| RagChunkScoreEntry { id, score })
            .collect(),
    }))
}

async fn rag_vectors_rank(Json(req): Json<RagVectorRankRequest>) -> Json<RagVectorRankResponse> {
    let best = deepseek_rag::vector::best_match(&req.query, &req.candidates);
    Json(RagVectorRankResponse {
        index: best.map(|(index, _)| index),
        similarity: best.map_or(0.0, |(_, similarity)| similarity),
    })
}

fn vector_binary_error(
    status: StatusCode,
    error: deepseek_rag::vector_binary::BinaryError,
) -> Response {
    (
        status,
        [(CONTENT_TYPE, "application/json")],
        Json(json!({
            "ok": false,
            "code": error.code(),
            "message": error.message(),
        })),
    )
        .into_response()
}

async fn rag_vectors_rank_binary(headers: HeaderMap, body: Bytes) -> Response {
    let expected = deepseek_rag::vector_binary::CONTENT_TYPE;
    let valid_content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(expected));
    if !valid_content_type {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [(CONTENT_TYPE, "application/json")],
            Json(json!({
                "ok": false,
                "code": "invalid_content_type",
                "message": "binary vector ranking requires the versioned binary content type",
            })),
        )
            .into_response();
    }
    let request = match deepseek_rag::vector_binary::decode_request(&body) {
        Ok(request) => request,
        Err(error) => {
            let status = if error == deepseek_rag::vector_binary::BinaryError::PayloadTooLarge {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return vector_binary_error(status, error);
        }
    };
    let best = match request.best_match() {
        Ok(best) => best,
        Err(error) => return vector_binary_error(StatusCode::UNPROCESSABLE_ENTITY, error),
    };
    let response = match deepseek_rag::vector_binary::encode_response(best) {
        Ok(response) => response,
        Err(error) => return vector_binary_error(StatusCode::UNPROCESSABLE_ENTITY, error),
    };
    (
        StatusCode::OK,
        [(CONTENT_TYPE, deepseek_rag::vector_binary::CONTENT_TYPE)],
        response,
    )
        .into_response()
}

async fn rag_citation_format(
    Json(req): Json<RagCitationFormatRequest>,
) -> Result<Json<RagCitationFormatResponse>, (StatusCode, Json<serde_json::Value>)> {
    match deepseek_rag::citation::format_citation(&req.source, req.start_line, req.end_line) {
        Ok(citation) => Ok(Json(RagCitationFormatResponse { citation })),
        Err(err) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )),
    }
}

async fn rag_index_validate(
    Json(req): Json<RagIndexValidateRequest>,
) -> Result<Json<RagIndexValidateResponse>, (StatusCode, Json<serde_json::Value>)> {
    let index = deepseek_rag::index::IndexMetadata { chunks: req.chunks };
    match deepseek_rag::index::validate_index_metadata(&index) {
        Ok(()) => Ok(Json(RagIndexValidateResponse {
            valid: true,
            error: None,
        })),
        Err(err) => Ok(Json(RagIndexValidateResponse {
            valid: false,
            error: Some(err.to_string()),
        })),
    }
}

async fn rag_document_prepare(body: Bytes) -> Json<serde_json::Value> {
    Json(deepseek_rag::document_preparation::prepare_document_bytes(
        &body,
    ))
}

fn liveness() -> HealthzResponse {
    HealthzResponse {
        ok: true,
        service: "deepseek-gateway-rs".to_string(),
        status: "ok".to_string(),
        version: gateway_version().to_string(),
        runtime: "local".to_string(),
        provider: "deepseek".to_string(),
        auth_enabled: auth::production_auth_enabled(),
    }
}

async fn healthz() -> Json<HealthzResponse> {
    Json(liveness())
}

async fn readyz() -> Json<serde_json::Value> {
    let configured = !std::env::var("DEEPSEEK_API_KEY")
        .unwrap_or_default()
        .trim()
        .is_empty();
    let root = scheduler_routes::runtime_root();
    let (tracing_state, overall_status) = tokio::task::spawn_blocking(move || {
        let (tracing, status) = trace_writer::readyz_tracing_check(&root);
        (tracing.to_string(), status.to_string())
    })
    .await
    .unwrap_or_else(|_| ("disabled".to_string(), "ready".to_string()));
    Json(json!({
        "status": overall_status,
        "version": gateway_version(),
        "checks": {
            "tracing": tracing_state,
            "model_provider": if configured { "configured" } else { "unconfigured" },
        }
    }))
}

/// Public `GET /api/config`. The fields are the ones the React shell reads
/// (`chatApi.ts`) and the ones the previous server put on this route.
async fn api_config() -> Json<serde_json::Value> {
    let default_model = std::env::var("DEEPSEEK_DEFAULT_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "deepseek-v4-pro".to_string());
    let mut models = vec![
        "deepseek-v4-pro".to_string(),
        "deepseek-v4-flash".to_string(),
    ];
    for model in native_llama::configured_models() {
        if !models.iter().any(|existing| existing == &model) {
            models.push(model);
        }
    }
    for model in provider_gateway::model_ids() {
        if !models.iter().any(|existing| existing == &model) {
            models.push(model);
        }
    }
    Json(json!({
        "version": gateway_version(),
        "hasServerKey": !std::env::var("DEEPSEEK_API_KEY").unwrap_or_default().trim().is_empty(),
        "hasSearch": !std::env::var("TAVILY_API_KEY").unwrap_or_default().trim().is_empty(),
        "defaultModel": default_model,
        "models": models,
        "providers": provider_gateway::status_snapshot(),
        "modelRoutes": {"fast": "deepseek-v4-flash", "expert": "deepseek-v4-pro"},
        "searchModes": ["off", "auto", "on"],
        "uploadLimits": {
            "fileMaxBytes": deepseek_policy::file_upload::MAX_UPLOAD_FILE_BYTES,
            "requestMaxBytes": deepseek_policy::file_upload::MAX_UPLOAD_BYTES,
            "maxFiles": 20,
        },
        "ocr": public_ocr_config(
            &std::env::var("OCR_ENABLED").unwrap_or_default(),
            &std::env::var("OCR_MODE").unwrap_or_default(),
        ),
        "mcp": {"enabled": true, "protocolVersion": "2025-06-18", "endpoint": "/mcp"},
        "a2a": {"enabled": true, "protocolVersion": "0.3.0", "endpoint": "/a2a"},
    }))
}

fn public_ocr_config(enabled: &str, mode: &str) -> Value {
    let enabled = matches!(
        enabled.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    );
    let normalized = mode.trim().to_ascii_lowercase();
    let mode = match normalized.as_str() {
        "fast" | "quality" => normalized.as_str(),
        _ => "balanced",
    };
    json!({"enabled": enabled, "mode": mode, "localOnly": false})
}

async fn api_providers_status() -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "providers": provider_gateway::status_snapshot(),
    }))
}

async fn models() -> (StatusCode, Json<serde_json::Value>) {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let mut catalog = request_preparation::native_model_catalog(created);
    if let Some(models) = catalog["data"].as_array_mut() {
        for model in native_llama::available_models().await {
            if !models.iter().any(|existing| existing["id"] == model) {
                models.push(json!({
                    "id": model,
                    "object": "model",
                    "created": created,
                    "owned_by": "local"
                }));
            }
        }
    }
    if let Some(models) = catalog["data"].as_array_mut() {
        for id in provider_gateway::model_ids() {
            if !models.iter().any(|model| model["id"] == id) {
                models.push(json!({"id": id, "object": "model", "created": created, "owned_by": "configured"}));
            }
        }
    }
    (StatusCode::OK, Json(catalog))
}

/// What the composition produced for one `/v1/chat/completions` request.
struct NativeChat {
    /// The assembled upstream body — `build_deepseek_request`'s output, not a thin
    /// OpenAI→upstream mapping.
    body: serde_json::Value,
    /// The credential the assembly validated. The oracle sends *this*, not a fresh
    /// environment read, so an explicit `apiKey` in the payload is honoured and a
    /// missing one has already failed closed.
    api_key: String,
    streaming: bool,
    model: String,
}

/// `NATIVE_MEMORY_WRITE_NOT_OWNED` — a turn that would write the memory store, which Python still
/// owns. Raised in two places, because the store has two reachable write paths on this route: the
/// turn's own explicit command (`apply_explicit_memory_command`, checked here) and the model
/// calling `forget_memory` (checked in [`chat_tool_loop`]).
pub(crate) const MEMORY_WRITE_NOT_OWNED: &str = "NATIVE_MEMORY_WRITE_NOT_OWNED";
/// `NATIVE_MEMORY_VECTOR_INDEX_NOT_REPRODUCIBLE` — the deployment has a `rag_vec` table.
const MEMORY_VECTOR_INDEX_NOT_REPRODUCIBLE: &str = "NATIVE_MEMORY_VECTOR_INDEX_NOT_REPRODUCIBLE";

/// The data-plane stores this process is allowed to write.
///
/// Two separate questions decide a write, and this list is the second one:
///
/// 1. **Has the deployment de-authorised Python?** — [`python_is_de_authorised`], the same signal
///    `deepseek_infra/infra/native_runtime/authority.py:assert_python_writer_allowed` reads
///    (`DEEPSEEK_RUNTIME_MODE=python_disabled`, ADR-0049's 4.9.4). Deliberately **not**
///    `DEEPSEEK_GO_CONTROL=1`: that is the *control* plane's mode, and the ADR hands the control plane
///    over one domain at a time while the data plane can still be Python's — reading it as data-plane
///    ownership would put two writers on one store.
/// 2. **Has this store been declared and cut over?** — `release/native_runtime_ownership_v1.json`
///    lists it as python -> rust with a cutover. `memory_store` and `reminders_store` both are, each at
///    4.9.4. A store that is **not** here stays refused whatever the mode says — setting the mode alone
///    must not be able to enable a store nobody declared — which is why the list is the second
///    condition rather than a detail of the first. A test pins it as a subset of the contract's.
pub(crate) const DECLARED_NATIVE_DATA_DOMAINS: [&str; 35] = [
    "memory_store",
    // The append-only catalog chain under `.backup-catalog/` and
    // `.backups/catalog/catalog-v1.jsonl`. Every Python mutation funnels through
    // `backup_catalog._append_entry`, which calls
    // `assert_python_writer_allowed("backup_catalog_store")`, and that assertion
    // denies only under PYTHON_DISABLED - the same condition this function checks.
    // The two halves therefore cannot write at once; verified by driving all three
    // runtime modes through both sides.
    "backup_catalog_store",
    // The DR evidence SQLite ledger under `.backup-dr/evidence.sqlite3`. Python's
    // writers gate on `assert_python_writer_allowed("backup_dr_ledger_store")`, which
    // likewise denies only under PYTHON_DISABLED; scrub evidence lands here under
    // `python_disabled`.
    "backup_dr_ledger_store",
    // Scheduled backup retention policies, scheduler retention_runs & trash journals.
    "backup_retention_store",
    // Authority history retention policies, checkpoints and compaction jobs.
    "authority_retention_store",
    // Replica repair/rebalance jobs under `.backup-rebalance/` & `.backup-replication/`.
    "backup_replication_store",
    // Target drain job queue under `.backup-drains/drains.sqlite3`.
    "backup_drain_store",
    // Policy write-continuity and failover state under `.backup-continuity/`.
    "backup_write_continuity_store",
    // Frozen manual/scheduled backup run plans under `.backup-run-plans/`.
    "backup_run_plan_store",
    // Verified spool staging under `.backup-spool/`.
    "backup_spool_store",
    // Rebuildable snapshot index under `.backup-index/index.sqlite3`.
    "backup_index_store",
    // Policy-retirement / tombstone job queue under `.backup-retirements/`.
    "backup_retirement_store",
    // Remote-restore component cache and session pin manifests under `.backup-component-cache/`.
    "backup_component_cache_store",
    "reminders_store",
    "project_metadata_store",
    "skills_store",
    // The sealed frontend replica mirror under `.backup-mirror/`: immutable generations
    // of age ciphertext plus the `HEAD.json` pointer. Same rule as the others — declared
    // python -> rust at 4.9.4, and only `python_disabled` lets this process write it.
    "frontend_mirror_store",
    "observability_trace_store",
    "generated_files_store",
    "restore_staging_store",
    // Autonomous resilience scheduler, wave, risk, SLO, and action-journal stores.
    "resilience_scheduler_store",
    // Resilience capacity forecast snapshots under `.resilience-capacity/`.
    "resilience_capacity_store",
    // Automation definitions, run history, and per-automation state under `.automation/`.
    "automation_store",
    // Semantic prompt/embedding response cache under `.semantic-cache/cache.sqlite3`.
    "semantic_cache_store",
    // Durable upstream retry request queue under `.request-queue/queue.sqlite3`.
    "request_queue_store",
    // Durable scheduler dead-letter queue under `.scheduler/scheduler.sqlite3`.
    "scheduler_dlq_store",
    // Daily token/cost budget ledger under `.budget/budget.sqlite3`.
    "budget_ledger_store",
    // Append-only tool/external-MCP policy audit journal under `.tool-audit/audit.jsonl`.
    "tool_audit_store",
    // Extracted file cache cleanup under `.file-cache/`.
    "file_cache_store",
    // Tavily search & URL fetch cache cleanup under `.search-cache/`.
    "search_cache_store",
    // Fleet resilience SLO ledger under `.resilience-slo/slo.sqlite3`.
    "resilience_slo_store",
    // Fleet resilience risk observation ledger under `.resilience-risk/risk.sqlite3`.
    "resilience_risk_store",
    // Autonomous resilience action journal under `.resilience-journal/journal.sqlite3`.
    "resilience_journal_store",
    // Wave orchestration state & schedules under `.resilience-waves/waves.sqlite3`.
    "resilience_wave_store",
    // Local BM25 + vector RAG SQLite index under `.local-rag/rag.sqlite3`.
    "local_rag_store",
];

/// Whether this process may write the store `domain` names.
///
/// Both conditions above, and the order matters only for the reader: an undeclared store is refused
/// even in a fully native deployment.
pub(crate) fn may_write_native_store(domain: &str) -> bool {
    DECLARED_NATIVE_DATA_DOMAINS.contains(&domain) && python_is_de_authorised()
}

/// Whether the deployment has de-authorised Python — ADR-0049's 4.9.4 mode.
pub(crate) fn python_is_de_authorised() -> bool {
    python_is_de_authorised_in(&std::env::var("DEEPSEEK_RUNTIME_MODE").unwrap_or_default())
}

/// [`python_is_de_authorised`] over an explicit mode string, so the rule is testable without env.
pub(crate) fn python_is_de_authorised_in(mode: &str) -> bool {
    mode.trim().eq_ignore_ascii_case("python_disabled")
}

/// `NATIVE_REMINDERS_WRITE_NOT_OWNED` — a turn that would write the reminders store, which is
/// undeclared and still Python's. A sibling of [`MEMORY_WRITE_NOT_OWNED`] rather than a shared code:
/// the two stores have different cutovers, and a caller that sees this one knows which store it was.
pub(crate) const REMINDERS_WRITE_NOT_OWNED: &str = "NATIVE_REMINDERS_WRITE_NOT_OWNED";

/// Refusal for a retained tool that would write a store this process does not own.
///
/// `None` means the call may proceed. The chat loop and the agent continuation
/// both use this gate, so a worker cannot delete memory or create a reminder
/// while Python still owns that store.
pub fn retained_store_denial(tool: &str) -> Option<Value> {
    if tool == "forget_memory" && !may_write_native_store("memory_store") {
        return Some(json!({
            "ok": false,
            "tool": tool,
            "error": "The memory store is still written by the Python runtime, so this \
                      gateway refuses to delete from it.",
            "code": MEMORY_WRITE_NOT_OWNED,
        }));
    }
    if tool == "create_reminder" && !may_write_native_store("reminders_store") {
        return Some(json!({
            "ok": false,
            "tool": tool,
            "error": "The reminders store is still written by the Python runtime, so this \
                      gateway refuses to create one rather than reporting a reminder that \
                      was never stored.",
            "code": REMINDERS_WRITE_NOT_OWNED,
        }));
    }
    None
}

/// `NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED` — `project.json` is still Python's.
/// The same signal as the memory and reminders refusals: the store is declared,
/// and only `DEEPSEEK_RUNTIME_MODE=python_disabled` lets this process write it.
pub(crate) const PROJECT_METADATA_WRITE_NOT_OWNED: &str = "NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED";

pub(crate) async fn chat_completions(
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let raw: serde_json::Value = serde_json::from_slice(&body).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": "request must be valid JSON",
                    "type": "invalid_request_error"
                }
            })),
        )
    })?;

    let local_only = provider_gateway::requires_local(&raw)?;
    let budget = provider_gateway::requested_budget(&raw)?;
    if native_llama::requests_local_model(raw.get("model")) {
        return native_llama::chat_completion(&raw).await;
    }
    if provider_gateway::recognizes(raw.get("model")) {
        return provider_gateway::chat_completion(&raw).await;
    }
    if local_only {
        return Err(provider_gateway::privacy_required());
    }

    // The body is built the way the oracle builds it: the OpenAI facade translates the
    // request into the internal payload (dropping everything it does not forward), the
    // payload is validated, and only then is the upstream body assembled. Building it
    // straight from the OpenAI request — what this route used to do — forwards `tools`,
    // `tool_choice`, `max_tokens`, `top_p` and `reasoning_effort`, none of which the
    // oracle forwards, and omits `thinkingEnabled`/`localBaseUrl`.
    //
    // Facade and validation run **before** the workspace is bound: the oracle validates
    // inside `call_deepseek`, before anything reads a store, so a request with no user turn
    // must be a `400` whether or not this process has a workspace root.
    let router = ModelRouterSettings::default();
    let api_key_fallback = std::env::var("DEEPSEEK_API_KEY").unwrap_or_default();
    let base_url = openai_facade::request_base_url(&headers);
    let mut prepared =
        native_chat::prepare_openai_chat(&raw, &base_url, &router, &api_key_fallback)
            .map_err(openai_app_error)?;
    if raw["tool_choice"] == "none" {
        prepared.payload["toolsEnabled"] = json!(false);
    }
    if let Some(summary) = provider_protocol::request_summary(&raw)
        .map_err(|message| openai_app_error(AppError::invalid_payload(message)))?
    {
        prepared.payload["contextSummary"] = json!(summary);
    }

    let assembly = assembly_env::NativeAssembly::from_env().map_err(openai_app_error)?;

    // When `rag_vec` exists, verify that statically linked `sqlite-vec` can evaluate a
    // `vec0` MATCH; refuse only if the table is unreadable rather than serving the
    // cosine fallback, whose hits differ in *membership*, not just order.
    let memory_index = deepseek_policy::memory_index::MemoryIndex::open(assembly.root());
    if let Some(Err(error)) = memory_index
        .as_ref()
        .map(deepseek_policy::memory_index::MemoryIndex::verify_vector_table_readable)
    {
        return Err(openai_app_error(AppError {
            message: error.to_string(),
            code: MEMORY_VECTOR_INDEX_NOT_REPRODUCIBLE,
            status: 501,
        }));
    }

    let root = assembly.root().to_path_buf();
    // Keep SDK-only metadata out of the frozen upstream request and memory command path.
    let mut request_payload = prepared.payload.clone();
    let scope = chat_telemetry::scope_payload(&raw);
    for key in ["projectId", "activeProjectId", "memoryScope"] {
        if scope[key].is_string() {
            request_payload[key] = scope[key].clone();
        }
    }
    if raw["semanticCacheEnabled"] == false {
        request_payload["semanticCacheEnabled"] = json!(false);
    }
    // The facade translation and the validation already ran, deliberately before the workspace
    // was bound, so this closure starts from that `prepared` rather than repeating the pair.
    let (outcome, consulted_file_index) =
        assembly.with_env(|env| -> Result<NativeChat, AppError> {
            let streaming = python_truthy(prepared.payload.get("stream").unwrap_or(&Value::Null));
            let model = prepared.validated.model.clone();

            // The message rules run here rather than with the validation above, and that placement is
            // forced: they are defined over `normalize_chat_messages`, whose first act is
            // `expanded_message_content(message)` (`deepseek_client.py:492`), so a turn that is blank
            // *before* expansion is not blank to them. They therefore need the expander, and the
            // expander needs the file cache. Running them before the memory read — instead of leaving
            // them to `build_deepseek_request` — is what keeps the oracle's order inside
            // `call_deepseek`: validate, message rules, memory, build.
            validate_request_messages(
                &prepared.payload,
                &prepared.validated.messages,
                env.expander,
            )?;

            // `.memory/memories.json` is a declared domain (`memory_store`, python -> rust, cutover
            // 4.9.4) and `one_table_one_authoritative_writer` is an invariant, so exactly one side
            // writes it. Which side is this turn's business, not a constant:
            //
            // - while Python is authoritative (`native_owns_memory_store()` false) this route must
            //   not write it, and answering a "记住: X" turn *without* saving would silently discard
            //   the instruction — so the turn is refused;
            // - once the mode says Python is de-authorised, the ported write half runs and this is
            //   the writer, which is what makes the handover a flip rather than a rewrite.
            let owns_memory_store = may_write_native_store("memory_store");
            let latest_query = latest_user_query(&prepared.payload);
            if !owns_memory_store && memory::has_explicit_memory_command(&latest_query) {
                return Err(AppError {
                    message: "This turn asks for a long-term memory to be saved or deleted. The \
                          memory store is still written by the Python runtime, so the native \
                          route refuses rather than answering without saving."
                        .to_string(),
                    code: MEMORY_WRITE_NOT_OWNED,
                    status: 501,
                });
            }

            let vector_error = std::cell::RefCell::new(None);
            let provider = |query: &str, scopes: &[String]| -> HashMap<String, i64> {
                match &memory_index {
                    Some(index) => match deepseek_policy::memory_index::memory_vector_hits(
                        index,
                        query,
                        scopes,
                        memory::MEMORY_RETRIEVE_LIMIT * 2,
                    ) {
                        Ok(hits) => hits,
                        Err(error) => {
                            *vector_error.borrow_mut() = Some(error);
                            HashMap::new()
                        }
                    },
                    None => HashMap::new(),
                }
            };
            let borrowed: &memory::VectorHits<'_> = &provider;
            let memory_state = if owns_memory_store {
                // The writer path, and the oracle's own function: the explicit command runs *before*
                // the retrieval so a memory saved this turn is retrievable in it, and its notice
                // reaches the prompt.
                memory::prepare_memory_state(&prepared.payload, &root, &SystemClock, Some(borrowed))
            } else {
                memory::prepare_memory_state_read_only(&prepared.payload, &root, Some(borrowed))
            };
            if let Some(error) = vector_error.into_inner() {
                return Err(AppError {
                    message: error.to_string(),
                    code: MEMORY_VECTOR_INDEX_NOT_REPRODUCIBLE,
                    status: 501,
                });
            }
            let assembled =
                native_chat::assemble_openai_chat(prepared, streaming, &memory_state, env)?;
            Ok(NativeChat {
                body: assembled.body,
                api_key: assembled.api_key,
                streaming,
                model,
            })
        });

    // The flag is set by the very call the oracle would have served, so it cannot drift
    // from `expanded_message_content`'s own trigger the way a duplicated predicate would.
    if consulted_file_index {
        return Err(openai_app_error(
            deepseek_policy::file_store::vector_index_not_ready(),
        ));
    }
    let outcome = outcome.map_err(openai_app_error)?;

    // The upstream credential comes from the assembled request, which is where the oracle
    // takes it; the client never supplies one (the facade does not forward credentials).
    let mut config = chat_execution::UpstreamConfig::from_env();
    if !outcome.api_key.is_empty() {
        config.api_key = outcome.api_key.clone();
    }
    let model = outcome.model.clone();
    use chat_telemetry::{ChatTrace, completion_headers};
    let trace = ChatTrace::new(&root, &model, outcome.streaming, "deepseek_api");
    let text_only = request_payload["toolsEnabled"] == false;
    let lookup = if text_only {
        semantic_cache::lookup_turn(&root, &request_payload, &outcome.body).await
    } else {
        None
    };
    let cache_miss = lookup
        .as_ref()
        .filter(|result| result.diagnostics["checked"] == true)
        .map(|_| false);
    if let Some(hit) = lookup.and_then(|result| result.hit) {
        let trace_id = trace
            .record(
                json!({
                    "id": hit.id, "semanticCacheHit": true,
                    "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                }),
                true,
                String::new(),
            )
            .await;
        let response = if outcome.streaming {
            chat_stream::cached_stream_response(
                &hit,
                now_unix_seconds(),
                raw["stream_options"]["include_usage"] == true,
            )
        } else {
            let result = chat_execution::ChatCompletionResult {
                id: json!(hit.id),
                model: hit.model,
                content: hit.content,
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
            };
            Json(chat_execution::openai_completion_response(
                &result,
                &model,
                now_unix_seconds(),
            ))
            .into_response()
        };
        return Ok(completion_headers(response, trace_id, Some(true), 0));
    }
    if let Some(limit) = budget {
        provider_gateway::check_deepseek_budget(limit, &model, &outcome.body)?;
    }
    if outcome.streaming {
        // The upstream turn is opened *before* the response is built so a
        // non-success upstream status can surface as an HTTP error. Once the
        // stream is open the status line is already on the wire, so any later
        // failure has to travel as an SSE error frame instead.
        let upstream = match chat_execution::open_chat_stream(&config, &outcome.body).await {
            Ok(upstream) => upstream,
            Err(error) => {
                trace
                    .record(Value::Null, false, chat_execution_error_message(&error))
                    .await;
                return Err(chat_execution_error(error));
            }
        };
        let created = now_unix_seconds();
        // Per request, exactly as on the non-streaming path: the executor's file
        // cache has to persist across this request's tool rounds, and the
        // workspace root and policy profile come from the server environment.
        let executor = chat_tool_loop::ToolRoundExecutor::from_env();
        let trace_id = trace.id();
        let response = chat_stream::streaming_response_with_telemetry(
            config,
            outcome.body,
            executor,
            upstream,
            &model,
            created,
            Some(chat_stream::OpenAiStreamTelemetry {
                root,
                assembly,
                payload: request_payload,
                include_usage: raw["stream_options"]["include_usage"] == true,
                trace,
            }),
        );
        return Ok(completion_headers(response, trace_id, cache_miss, 0));
    }
    // The tool executor is per request: its file cache persists across this
    // request's calls, which is the WorkspaceContext contract. The workspace
    // root and the policy profile come from the server environment.
    let executor = chat_tool_loop::ToolRoundExecutor::from_env();
    let completed = if text_only {
        chat_tool_loop::execute_chat_turn_with_limit(&config, &outcome.body, &executor, 0).await
    } else {
        chat_tool_loop::execute_chat_turn(&config, &outcome.body, &executor).await
    };
    let nonstream_result = match completed {
        Ok(completed) => chat_execution::final_answer(&completed.turn, &completed.usage)
            .map(|result| (result, completed)),
        Err(error) => Err(error),
    };
    match nonstream_result {
        Ok((result, completed)) => {
            let completion =
                chat_execution::openai_completion_response(&result, &model, now_unix_seconds());
            let trace_id = if may_write_native_store("budget_ledger_store")
                || may_write_native_store("observability_trace_store")
                || may_write_native_store("semantic_cache_store")
            {
                let trace_root = root;
                let trace_model = model;
                let trace_out = completion.clone();
                let tool_calls_i64 = completed.tool_call_count as i64;
                let text_cacheable = text_only && completed.tool_names.is_empty();
                let spend_usage = completed.usage;
                let turn = completed.turn;
                let cache_body = outcome.body;
                tokio::task::spawn_blocking(move || {
                    chat_ndjson::record_turn_spend(
                        &assembly,
                        &request_payload,
                        &trace_model,
                        &spend_usage,
                        tool_calls_i64,
                        0,
                    );
                    if text_cacheable && turn.finish_reason.as_deref() == Some("stop") {
                        semantic_cache::store(
                            &trace_root,
                            &request_payload,
                            &cache_body,
                            &trace_model,
                            &turn.content(),
                            "",
                            &spend_usage,
                            tool_calls_i64 != 0,
                        );
                    }
                    trace.finish(&trace_out, false, "")
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            Ok(completion_headers(
                Json(completion).into_response(),
                trace_id,
                cache_miss,
                0,
            ))
        }
        Err(error) => {
            trace
                .record(Value::Null, false, chat_execution_error_message(&error))
                .await;
            Err(chat_execution_error(error))
        }
    }
}

/// Report an assembly failure in the oracle's envelope: `{"error": <message>, "code":
/// <code>}` with `AppError.status`.
///
/// This is the shape `AppError.to_response()` produces and the FastAPI handler returns, so
/// a client that reads `error` as a string and `code` as the machine-readable field sees
/// what the Python runtime already sends. The frozen REST inventory records this route but
/// no error envelope, so the shape is a compatibility choice rather than a frozen byte —
/// and it is the oracle's, which is the behaviour being preserved.
fn openai_app_error(error: AppError) -> (StatusCode, Json<serde_json::Value>) {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(json!({"error": error.message, "code": error.code})),
    )
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Report a native execution failure with the OpenAI-compatible envelope and a
/// status that distinguishes local misconfiguration from upstream trouble.
fn chat_execution_error_message(error: &chat_execution::ChatExecutionError) -> String {
    match error {
        chat_execution::ChatExecutionError::UpstreamStatus { status } => {
            format!("upstream completion failed with status {status}")
        }
        chat_execution::ChatExecutionError::SchedulerOverloaded => {
            "Request scheduler is overloaded; please retry shortly".to_string()
        }
        chat_execution::ChatExecutionError::SchedulerTimeout => {
            "Timed out waiting for a request scheduler slot".to_string()
        }
        other => other.code().to_ascii_lowercase().replace('_', " "),
    }
}

fn chat_execution_error(
    error: chat_execution::ChatExecutionError,
) -> (StatusCode, Json<serde_json::Value>) {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_GATEWAY);
    let message = chat_execution_error_message(&error);
    (
        status,
        Json(json!({
            "error": {
                "code": error.code(),
                "message": message,
                "type": "upstream_error"
            }
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use std::fs;
    use std::path::Path as FsPath;
    use tower::ServiceExt;

    async fn send_request(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<String>,
    ) -> (StatusCode, String) {
        let body = body.map(Body::from).unwrap_or(Body::empty());
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Content-Type", "application/json")
            .body(body)
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    // The route reads its server-side credential fallback from the process environment, so a
    // test that needs a credential has to set one, and a test that needs *no* credential has to
    // clear whatever the developer's shell exported — otherwise these cases pass or fail by
    // accident. A blocking `std::sync::MutexGuard` cannot be held across `.await` (clippy's
    // `await_holding_lock`), so this is the hand-rolled spin flag `tests/chat_execution.rs` and
    // `tests/chat_stream.rs` already use, released by `EnvGuard::drop`.
    static ENV_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct EnvLock;

    impl EnvLock {
        fn acquire() -> Self {
            use std::sync::atomic::Ordering;
            while ENV_BUSY
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                std::thread::yield_now();
            }
            Self
        }
    }

    impl Drop for EnvLock {
        fn drop(&mut self) {
            ENV_BUSY.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// `DEEPSEEK_API_KEY` and a workspace root, both forced for the lifetime of the guard.
    ///
    /// The root is needed by any case that gets past the credential, model and `messages` checks:
    /// `/v1/chat/completions` binds the assembly from there, and the message rules expand each
    /// turn's content, so they read the file cache the same way the memory store and the budget
    /// ledger do. Without a root such a case answers `500 DEEPSEEK_INFRA_ROOT is not set`.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
        _root: tempfile::TempDir,
    }

    impl EnvGuard {
        fn api_key(value: &str) -> Self {
            Self::with(&[("DEEPSEEK_API_KEY", value)])
        }

        /// `pairs` forced for the guard's lifetime, with a workspace root installed alongside them —
        /// the route binds the assembly, so any case that gets past validation needs one.
        fn with(pairs: &[(&'static str, &str)]) -> Self {
            let _root = tempfile::tempdir().expect("a temp workspace root");
            let root_path = _root
                .path()
                .to_str()
                .expect("a utf-8 temp path")
                .to_string();
            let mut saved = Vec::new();
            for (name, value) in std::iter::once(("DEEPSEEK_INFRA_ROOT", root_path.as_str()))
                .chain(pairs.iter().copied())
            {
                saved.push((name, std::env::var(name).ok()));
                // `set_var` is `unsafe` in edition 2024; `EnvLock` is what makes it sound here, by
                // keeping these mutations away from other tests' threads for its lifetime.
                unsafe { std::env::set_var(name, value) };
            }
            Self { saved, _root }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    async fn send_bytes(
        app: Router,
        uri: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, String, Vec<u8>) {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, content_type, bytes.to_vec())
    }

    fn write_frontend_fixture(root: &FsPath) {
        fs::create_dir_all(root.join("ui/assets")).unwrap();
        fs::create_dir_all(root.join("icons")).unwrap();
        fs::write(
            root.join("ui/index.html"),
            "<!doctype html><main>native ui</main>",
        )
        .unwrap();
        fs::write(
            root.join("ui/assets/app-0123456789abcdef.js"),
            "globalThis.__nativeUi = true;",
        )
        .unwrap();
        fs::write(root.join("icons/app.svg"), "<svg></svg>").unwrap();
        fs::write(
            root.join("ui/manifest-root.webmanifest"),
            r#"{"name":"DeepSeek Infra"}"#,
        )
        .unwrap();
        fs::write(
            root.join("ui/sw-root-0123456789abcdef.js"),
            "self.__nativeWorker = true;",
        )
        .unwrap();
    }

    async fn get_response(app: Router, uri: &str) -> Response {
        app.oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn response_body(response: Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[test]
    fn production_app_rejects_a_missing_frontend_build() {
        let temp = tempfile::tempdir().unwrap();
        let error = create_production_app(temp.path()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains("static/ui/index.html"));
    }

    #[tokio::test]
    async fn production_app_serves_index_and_spa_routes_with_security_headers() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        let app = create_production_app(temp.path()).unwrap();

        for uri in ["/", "/ui", "/conversations/conv-1"] {
            let response = get_response(app.clone(), uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
            assert!(response.headers().contains_key("x-deepseek-request-id"));
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            assert!(response_body(response).await.contains("native ui"));
        }
    }

    #[tokio::test]
    async fn production_app_serves_assets_with_the_frozen_cache_contract() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        let app = create_production_app(temp.path()).unwrap();

        let hashed = get_response(app.clone(), "/ui/assets/app-0123456789abcdef.js").await;
        assert_eq!(hashed.status(), StatusCode::OK);
        assert_eq!(
            hashed.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert!(response_body(hashed).await.contains("__nativeUi"));

        let ordinary = get_response(app, "/icons/app.svg").await;
        assert_eq!(ordinary.status(), StatusCode::OK);
        assert_eq!(ordinary.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(ordinary.headers()[header::CONTENT_TYPE], "image/svg+xml");
    }

    #[tokio::test]
    async fn production_app_preserves_root_pwa_aliases() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        let app = create_production_app(temp.path()).unwrap();

        let manifest = get_response(app.clone(), "/manifest.webmanifest").await;
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(manifest.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(
            manifest.headers()[header::CONTENT_TYPE],
            "application/manifest+json"
        );

        let worker = get_response(app, "/sw-0123456789abcdef.js").await;
        assert_eq!(worker.status(), StatusCode::OK);
        assert_eq!(
            worker.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert!(response_body(worker).await.contains("__nativeWorker"));
    }

    #[tokio::test]
    async fn production_app_never_turns_missing_assets_or_traversal_into_spa_success() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        fs::write(
            temp.path().parent().unwrap().join("outside-secret"),
            "secret",
        )
        .unwrap();
        let app = create_production_app(temp.path()).unwrap();

        for uri in [
            "/ui/assets/missing.js",
            "/icons",
            "/%2e%2e/outside-secret",
            "/ui/%2e%2e/%2e%2e/outside-secret",
            "/%5coutside-secret",
            "/legacy",
        ] {
            let response = get_response(app.clone(), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(
                !response_body(response).await.contains("native ui"),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn production_routes_take_precedence_and_static_post_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        let app = create_production_app_with_auth(
            temp.path(),
            auth::ProductionAuth {
                enabled: true,
                token: String::new(),
            },
        )
        .unwrap();

        let api = get_response(app.clone(), "/api/policies").await;
        assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
        let unauthorized =
            serde_json::from_str::<serde_json::Value>(&response_body(api).await).unwrap();
        assert_eq!(unauthorized["error"], "Auth required");
        assert_eq!(unauthorized["code"], "unauthorized");

        let post = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/conversations/conv-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn production_models_and_api_accept_bearer_then_enforce_proxy_readiness() {
        let temp = tempfile::tempdir().unwrap();
        write_frontend_fixture(temp.path());
        let app = create_production_app_with_auth(
            temp.path(),
            auth::ProductionAuth {
                enabled: true,
                token: "gateway-test-token".to_string(),
            },
        )
        .unwrap();

        let denied = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let denied = app.clone().oneshot(denied).await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let allowed = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header(header::AUTHORIZATION, "Bearer gateway-test-token")
            .body(Body::empty())
            .unwrap();
        let allowed = app.clone().oneshot(allowed).await.unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let catalog: serde_json::Value =
            serde_json::from_str(&response_body(allowed).await).unwrap();
        assert_eq!(catalog["object"], "list");

        let proxy = Request::builder()
            .method("GET")
            .uri("/api/policies")
            .header(header::AUTHORIZATION, "Bearer gateway-test-token")
            .body(Body::empty())
            .unwrap();
        let proxy = app.oneshot(proxy).await.unwrap();
        assert_eq!(proxy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response_body(proxy).await).unwrap()["error"]
                ["code"],
            "GO_CONTROL_PROXY_NOT_READY"
        );
    }

    #[test]
    fn gateway_version_matches_core() {
        assert_eq!(
            gateway_version(),
            include_str!("../../../../VERSION").trim()
        );
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let app = create_app();
        let (status, body) = send_request(app, "GET", "/healthz", None).await;
        assert_eq!(status, StatusCode::OK);
        let health: HealthzResponse = serde_json::from_str(&body).unwrap();
        assert!(health.ok);
        assert_eq!(health.service, "deepseek-gateway-rs");
    }

    #[tokio::test]
    async fn models_returns_native_catalog_matching_prepare_request() {
        let app = create_app();
        let (status, body) = send_request(app, "GET", "/v1/models", None).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["object"], "list");
        let data = response["data"].as_array().expect("catalog data");
        let ids: Vec<&str> = data
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, request_preparation::CATALOG_MODEL_IDS);
        for entry in data {
            assert_eq!(entry["object"], "model");
            assert_eq!(entry["owned_by"], "deepseek-infra");
            assert!(entry["created"].as_i64().unwrap() > 0);
            assert!(
                request_preparation::prepare_request(&json!({
                    "model": entry["id"],
                    "messages": [{"role": "user", "content": "catalog"}]
                }))
                .is_ok(),
                "{}",
                entry["id"]
            );
        }
        assert!(response.get("error").is_none());
    }

    /// A missing `model` is **accepted**, not rejected.
    ///
    /// `openai_to_internal_payload` substitutes `settings.default_model` for a falsy `model`
    /// (`openai_api.py:36`), so the oracle answers a request without one using the default.
    /// This route used to reject it with `400`; that was its own divergence, not the oracle's
    /// rule, and `openai_facade_parity_probe`'s `default-model-when-absent` case is what pins
    /// the fallback. The assertion is made at the composition boundary rather than over HTTP
    /// because the route's next step needs a bound workspace, and what this case is about is
    /// the translation, not the workspace.
    #[test]
    fn a_missing_model_falls_back_to_the_default_rather_than_being_rejected() {
        let router = deepseek_policy::model_router::ModelRouterSettings::default();
        let prepared = native_chat::prepare_openai_chat(
            &json!({"messages": [{"role": "user", "content": "hello"}]}),
            "http://127.0.0.1:8000",
            &router,
            "test-key",
        )
        .expect("a missing model is not an error");
        assert_eq!(prepared.validated.model, "deepseek-v4-pro");
    }

    #[tokio::test]
    async fn chat_rejects_empty_messages() {
        let app = create_app();
        let body = r#"{"model":"deepseek-v4-pro","messages":[]}"#;
        let (status, _body) =
            send_request(app, "POST", "/v1/chat/completions", Some(body.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The ownership signal is the mode, and only the mode.
    ///
    /// `DEEPSEEK_GO_CONTROL=1` means the Go *control* plane is authoritative; the data plane can
    /// still be Python's during that window, so reading it as ownership of the memory store would put
    /// two writers on one file — the thing ADR-0049 forbids. The table below is the counterpart of
    /// `authority.py`'s rule for data domains, and it deliberately ignores the Go flag.
    #[test]
    fn the_memory_store_owner_is_the_mode_and_not_go_control() {
        let _env = EnvLock::acquire();
        assert!(!python_is_de_authorised_in(""));
        assert!(!python_is_de_authorised_in("python_authoritative"));
        assert!(!python_is_de_authorised_in("shadow"));
        assert!(!python_is_de_authorised_in("go_authoritative"));
        assert!(python_is_de_authorised_in("python_disabled"));
        // Case and surrounding whitespace are the reader's own tolerance, not a second spelling.
        assert!(python_is_de_authorised_in(" Python_Disabled "));

        let _go = EnvGuard::with(&[("DEEPSEEK_GO_CONTROL", "1"), ("DEEPSEEK_RUNTIME_MODE", "")]);
        assert!(
            !python_is_de_authorised(),
            "DEEPSEEK_GO_CONTROL is the control plane and must not grant the data plane"
        );
        assert!(!may_write_native_store("project_metadata_store"));
        assert!(!may_write_native_store("backup_retirement_store"));
        assert!(!may_write_native_store("backup_component_cache_store"));
        assert!(!may_write_native_store("resilience_scheduler_store"));
        assert!(!may_write_native_store("resilience_capacity_store"));
        assert!(!may_write_native_store("observability_trace_store"));
        assert!(!may_write_native_store("backup_drain_store"));
        assert!(!may_write_native_store("automation_store"));
        assert!(!may_write_native_store("semantic_cache_store"));
        assert!(!may_write_native_store("request_queue_store"));
        assert!(!may_write_native_store("scheduler_dlq_store"));
        assert!(!may_write_native_store("budget_ledger_store"));
        assert!(!may_write_native_store("tool_audit_store"));
        assert!(!may_write_native_store("file_cache_store"));
        assert!(!may_write_native_store("search_cache_store"));
        assert!(!may_write_native_store("resilience_slo_store"));
        assert!(!may_write_native_store("resilience_risk_store"));
        assert!(!may_write_native_store("resilience_journal_store"));
        assert!(!may_write_native_store("resilience_wave_store"));
        assert!(!may_write_native_store("local_rag_store"));
        // With the Go flag still set, the mode alone flips it: the store's owner is a mode question.
        let _mode = EnvGuard::with(&[("DEEPSEEK_RUNTIME_MODE", "python_disabled")]);
        assert!(python_is_de_authorised());
        // ...and the mode alone is not enough: the store has to be declared as well.
        assert!(may_write_native_store("memory_store"));
        assert!(may_write_native_store("reminders_store"));
        assert!(may_write_native_store("project_metadata_store"));
        assert!(may_write_native_store("backup_retirement_store"));
        assert!(may_write_native_store("backup_component_cache_store"));
        assert!(may_write_native_store("resilience_scheduler_store"));
        assert!(may_write_native_store("resilience_capacity_store"));
        assert!(may_write_native_store("observability_trace_store"));
        assert!(may_write_native_store("backup_drain_store"));
        assert!(may_write_native_store("automation_store"));
        assert!(may_write_native_store("semantic_cache_store"));
        assert!(may_write_native_store("request_queue_store"));
        assert!(may_write_native_store("scheduler_dlq_store"));
        assert!(may_write_native_store("budget_ledger_store"));
        assert!(may_write_native_store("tool_audit_store"));
        assert!(may_write_native_store("file_cache_store"));
        assert!(may_write_native_store("search_cache_store"));
        assert!(may_write_native_store("resilience_slo_store"));
        assert!(may_write_native_store("resilience_risk_store"));
        assert!(may_write_native_store("resilience_journal_store"));
        assert!(may_write_native_store("resilience_wave_store"));
        assert!(may_write_native_store("local_rag_store"));
        // A third condition, in effect: the contract declaring a domain does not make *this* gateway
        // its writer. `s3_minio_streaming` is declared python -> rust, and the gateway must still
        // refuse it — an undeclared-here store stays refused whatever the mode says.
        assert!(!may_write_native_store("s3_minio_streaming"));
    }

    /// The writable-stores list must be the contract's list, not a second opinion.
    ///
    /// `release/native_runtime_ownership_v1.json` is the authority for which stores have cut over, so
    /// this pins the two together: declaring a domain without adding it here would leave the route
    /// refusing a store it owns, and adding one here without declaring it would put a second writer on
    /// a store the contract still gives to Python.
    #[test]
    fn the_writable_stores_are_the_ones_the_contract_declares() {
        let contract: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../release/native_runtime_ownership_v1.json"),
            )
            .expect("the ownership contract is readable from the crate root"),
        )
        .expect("the ownership contract is JSON");
        let mut declared: Vec<&str> = contract["domains"]
            .as_array()
            .expect("domains[] is an array")
            .iter()
            .filter(|item| {
                (item["current_owner"] == json!("python") || item["current_owner"] == json!("rust"))
                    && item["target_owner"] == json!("rust")
                    && item["durable_store"] == json!("rust_data")
            })
            .filter_map(|item| item["id"].as_str())
            .collect();
        declared.sort_unstable();
        // A **subset**, not equality: the contract also declares stores this gateway has nothing to
        // do with (`s3_minio_streaming`, `transfer_jobs`, the crypto/verification domains — nine of
        // them carry `durable_store: rust_data`). What must never happen is this list inventing
        // ownership the contract has not declared, because that is the second writer it forbids.
        for domain in DECLARED_NATIVE_DATA_DOMAINS {
            assert!(
                declared.contains(&domain),
                "{domain} is writable here but the contract does not declare it python -> rust"
            );
        }
        // And the one this route actually predicates on is in it, so the list is not decorative.
        assert!(DECLARED_NATIVE_DATA_DOMAINS.contains(&"memory_store"));
    }

    /// With no credential the route fails closed, and it answers with the oracle's own error.
    ///
    /// Wiring the assembly moved this case from `503 NATIVE_CHAT_UPSTREAM_CREDENTIAL_MISSING` to
    /// `400 missing_api_key`: the route now validates through the facade's
    /// `validate_deepseek_payload` (`deepseek_client.py:198-201`), which checks the credential
    /// **first** and raises `AppError`'s default status, 400. 400 is what the oracle answers —
    /// the 503 was this route's own divergence — and the credential check further down can no
    /// longer fire here, because validation has already required a non-empty key.
    ///
    /// `DEEPSEEK_API_KEY` is forced empty so a developer shell that exports one cannot silently
    /// turn this case into a different request.
    #[tokio::test]
    async fn chat_reports_missing_upstream_credential_instead_of_a_stub() {
        let _env = EnvLock::acquire();
        let _key = EnvGuard::api_key("");
        let app = create_app();
        let body = r#"{"model":"deepseek-v4-pro","messages":[{"role":"user","content":"hello"}]}"#;
        let (status, response_body) =
            send_request(app, "POST", "/v1/chat/completions", Some(body.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["code"], "missing_api_key", "{response_body}");
        assert!(!response_body.contains("chatcmpl-stub"));
        assert!(
            response.get("choices").is_none(),
            "a failed request must not carry a completion: {response_body}"
        );
    }

    /// `/v1/chat/completions` runs the oracle's own preparation layer, in the oracle's order.
    ///
    /// `validate_deepseek_payload` checks the credential **first** (`deepseek_client.py:198`), so
    /// a credential has to be present for these cases to reach the model allowlist, the user-turn
    /// requirement and the compression conflict at all. That ordering is itself part of the
    /// contract: with no key the only answer this route gives is `400 missing_api_key`.
    #[tokio::test]
    async fn chat_enforces_the_shared_preparation_rules() {
        let _env = EnvLock::acquire();
        let _key = EnvGuard::api_key("test-key");
        let app = create_app();

        // No user turn -> the oracle's user-message requirement.
        let body =
            r#"{"model":"deepseek-v4-pro","messages":[{"role":"assistant","content":"hi"}]}"#;
        let (status, response_body) = send_request(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            // The oracle's own wording and casing (`deepseek_client.py:245`), not the thinner
            // validator's `a user message is required` that this route used to raise.
            response_body.contains("A user message is required"),
            "unexpected body: {response_body}"
        );

        // Unsupported model -> the shared model allowlist, not a free-form string.
        let body = r#"{"model":"gpt-9","messages":[{"role":"user","content":"hi"}]}"#;
        let (status, _) = send_request(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // More than MESSAGE_HARD_LIMIT turns without a context summary -> 409,
        // matching the oracle's CONTEXT_COMPRESSION_REQUIRED conflict.
        let mut messages = Vec::new();
        for index in 0..=request_preparation::MESSAGE_HARD_LIMIT {
            messages.push(json!({"role": "user", "content": format!("turn {index}")}));
        }
        let body = json!({"model": "deepseek-v4-pro", "messages": messages}).to_string();
        let (status, response_body) =
            send_request(app, "POST", "/v1/chat/completions", Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            // The oracle's sentence (`deepseek_client.py:231`), not the thinner validator's
            // `context compression is required`.
            response_body
                .contains("Context compression required before sending more than 40 messages."),
            "unexpected body: {response_body}"
        );
    }

    #[tokio::test]
    async fn gateway_request_prepare_endpoint_returns_normalized_contract() {
        let app = create_app();
        let body = r#"{"model":"fast","messages":[{"role":"user","content":" 你好 🚀 "}],"tools":[],"tool_choice":"auto","temperature":1}"#;
        let (status, response_body) = send_request(
            app,
            "POST",
            "/gateway/request/prepare",
            Some(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["request"]["model"], "deepseek-v4-flash");
        assert_eq!(response["request"]["messages"][0]["content"], "你好 🚀");
        assert!(response["request"].get("tools").is_none());
    }

    #[tokio::test]
    async fn gateway_request_prepare_endpoint_returns_stable_error_code() {
        let app = create_app();
        let body = r#"{"model":"deepseek-v4-pro","messages":[{"role":"owner","content":"hello"}]}"#;
        let (status, response_body) = send_request(
            app,
            "POST",
            "/gateway/request/prepare",
            Some(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], "invalid_message_role");
    }

    #[tokio::test]
    async fn gateway_request_prepare_endpoint_rejects_malformed_json() {
        let app = create_app();
        let (status, response_body) = send_request(
            app,
            "POST",
            "/gateway/request/prepare",
            Some("{".to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], "invalid_request");
    }

    #[tokio::test]
    async fn mcp_protocol_prepare_endpoint_returns_python_owned_descriptor() {
        let app = create_app();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": " search ", "arguments": {"query": "Rust MCP 中文🚀"}}
        })
        .to_string();
        let (status, response_body) =
            send_request(app, "POST", "/mcp/request/prepare", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["messageType"], "request");
        assert_eq!(response["request"]["params"]["name"], "search");
        assert_eq!(
            response["request"]["params"]["arguments"]["query"],
            "Rust MCP 中文🚀"
        );
        assert_eq!(response["routing"]["owner"], "python");
        assert!(response.get("result").is_none());
    }

    #[tokio::test]
    async fn mcp_protocol_prepare_endpoint_returns_stable_error_mapping() {
        let app = create_app();
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}).to_string();
        let (status, response_body) =
            send_request(app, "POST", "/mcp/request/prepare", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], "invalid_params");
        assert_eq!(response["jsonRpcCode"], -32602);
    }

    #[tokio::test]
    async fn mcp_protocol_prepare_endpoint_rejects_malformed_json() {
        let app = create_app();
        let (status, response_body) =
            send_request(app, "POST", "/mcp/request/prepare", Some("{".to_string())).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&response_body).unwrap();
        assert_eq!(response["code"], "parse_error");

        let app = create_app();
        let alias_body = json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string();
        let (alias_status, alias_response) =
            send_request(app, "POST", "/mcp", Some(alias_body)).await;
        assert_eq!(alias_status, StatusCode::OK);
        let alias_response = serde_json::from_str::<serde_json::Value>(&alias_response).unwrap();
        assert_eq!(alias_response["id"], 1);
        assert_eq!(alias_response["result"], json!({}));
        assert!(alias_response.get("error").is_none());
    }

    #[tokio::test]
    async fn mcp_initialize_and_tools_call_are_native() {
        let app = create_app();
        let init = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "native-test", "version": "1"}
            }
        })
        .to_string();
        let (status, body) = send_request(app.clone(), "POST", "/mcp", Some(init)).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(response["result"]["serverInfo"]["name"], "deepseek-infra");
        assert!(
            response["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("Tool Hub")
        );
        assert!(response.get("error").is_none());

        let list = json!({"jsonrpc":"2.0","id":8,"method":"tools/list"}).to_string();
        let (list_status, list_body) = send_request(app.clone(), "POST", "/mcp", Some(list)).await;
        assert_eq!(list_status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_str(&list_body).unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"python_eval"));

        let tools = json!({
            "jsonrpc":"2.0",
            "id":9,
            "method":"tools/call",
            "params":{"name":"python_eval","arguments":{"expression":"2+2"}}
        })
        .to_string();
        let (tool_status, tool_body) = send_request(app, "POST", "/mcp", Some(tools)).await;
        assert_eq!(tool_status, StatusCode::OK);
        let tool_response: serde_json::Value = serde_json::from_str(&tool_body).unwrap();
        assert!(tool_response.get("error").is_none());
        assert_eq!(tool_response["result"]["isError"], false);
        assert_eq!(
            tool_response["result"]["structuredContent"]["result"]["result"],
            "4"
        );
    }

    #[tokio::test]
    async fn unimplemented_public_routes_never_claim_native_success() {
        let _a2a = crate::a2a_hub::TEST_LOCK.lock().await;
        let _env = EnvLock::acquire();
        let app = create_app();
        let (card_status, card_body) =
            send_request(app.clone(), "GET", "/.well-known/agent-card.json", None).await;
        assert_eq!(card_status, StatusCode::OK);
        let card: serde_json::Value = serde_json::from_str(&card_body).unwrap();
        assert_eq!(card["protocolVersion"], "0.3.0");
        assert_eq!(card["name"], "DeepSeek Infra Orchestrator");
        assert_eq!(card["capabilities"]["streaming"], true);
        assert!(
            card["url"]
                .as_str()
                .unwrap()
                .ends_with("/a2a/agents/orchestrator")
        );

        let a2a_body = json!({"jsonrpc":"2.0","id":"a2a-1","method":"message/send"});
        let (a2a_status, a2a_response) =
            send_request(app.clone(), "POST", "/a2a", Some(a2a_body.to_string())).await;
        assert_eq!(a2a_status, StatusCode::OK);
        let a2a_response = serde_json::from_str::<serde_json::Value>(&a2a_response).unwrap();
        assert_eq!(a2a_response["error"]["code"], -32602);
        assert_eq!(a2a_response["id"], "a2a-1");
        assert!(a2a_response.get("result").is_none());

        let (proxy_status, proxy_body) = send_request(app, "GET", "/api/policies", None).await;
        assert_eq!(proxy_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&proxy_body).unwrap()["error"]["code"],
            "GO_CONTROL_PROXY_NOT_READY"
        );
    }

    #[tokio::test]
    async fn tool_policy_status_is_native_not_go_proxy() {
        let app = create_app();
        let (status, body) = send_request(app.clone(), "GET", "/api/tool-policy", None).await;
        assert_eq!(status, StatusCode::OK);
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["toolPolicy"]["enabled"], true);
        assert_eq!(payload["toolPolicy"]["enforceSchema"], false);
        assert!(
            payload["toolPolicy"]["tools"]
                .as_array()
                .map(|tools| tools.len())
                .unwrap_or(0)
                >= 28
        );
        assert!(payload["audit"].is_array());

        let (limited_status, limited_body) =
            send_request(app, "GET", "/api/tool-policy?limit=not-a-number", None).await;
        assert_eq!(limited_status, StatusCode::OK);
        let limited: serde_json::Value = serde_json::from_str(&limited_body).unwrap();
        assert_eq!(limited["ok"], true);
    }

    #[tokio::test]
    async fn budget_status_is_native_not_go_proxy() {
        let app = create_app();
        let (status, body) = send_request(app.clone(), "GET", "/api/budget", None).await;
        assert_eq!(status, StatusCode::OK);
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["budget"]["enabled"], true);
        assert_eq!(payload["budget"]["scope"], "global");
        assert_eq!(payload["budget"]["overBudget"]["exceeded"], false);
        assert!(payload["budget"]["today"].is_object());

        let (scoped_status, scoped_body) =
            send_request(app, "GET", "/api/budget?scope=agent", None).await;
        assert_eq!(scoped_status, StatusCode::OK);
        let scoped: serde_json::Value = serde_json::from_str(&scoped_body).unwrap();
        assert_eq!(scoped["budget"]["scope"], "agent");
    }

    #[tokio::test]
    async fn rag_status_is_native_not_go_proxy() {
        let app = create_app();
        let (status, body) = send_request(app, "GET", "/api/rag/status", None).await;
        assert_eq!(status, StatusCode::OK);
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["localRag"]["enabled"], true);
        assert_eq!(payload["localRag"]["sqliteVecAvailable"], false);
        assert_eq!(payload["localRag"]["indexedItems"], 0);
        assert_eq!(payload["localRag"]["hybridSearch"], "bm25+vector");
    }

    #[tokio::test]
    async fn gateway_status_is_native_not_go_proxy() {
        let app = create_app();
        let (status, body) = send_request(app, "GET", "/api/gateway/status", None).await;
        assert_eq!(status, StatusCode::OK);
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["gateway"]["contextManager"]["enabled"], true);
        assert_eq!(
            payload["gateway"]["contextManager"]["toolOrder"],
            "function.name"
        );
        assert_eq!(
            payload["gateway"]["contextManager"]["slidingWindowMessages"],
            36
        );
        assert_eq!(payload["gateway"]["requestQueue"]["ported"], false);
        assert_eq!(payload["gateway"]["scheduler"]["ported"], false);
        assert!(payload["gateway"]["requestQueue"].get("counts").is_none());
    }

    /// Streaming is a first-class transport, so `stream: true` must not be refused as
    /// unimplemented — and whatever refuses it has to refuse with ordinary JSON, before any SSE
    /// frame reaches the client.
    ///
    /// With no credential the refusal is `400 missing_api_key` from validation, which the ordered
    /// validation makes the first thing this route can say. The name therefore says what the case
    /// proves — the refusal arrives before any frame — rather than naming a layer.
    #[tokio::test]
    async fn chat_accepts_streaming_and_refuses_before_any_frame() {
        let _env = EnvLock::acquire();
        let _key = EnvGuard::api_key("");
        let app = create_app();
        let body = r#"{"model":"deepseek-v4-pro","messages":[{"role":"user","content":"hello"}],"stream":true}"#;
        let (status, response) =
            send_request(app, "POST", "/v1/chat/completions", Some(body.to_string())).await;
        assert_ne!(
            status,
            StatusCode::NOT_IMPLEMENTED,
            "streaming must not be refused as unimplemented: {response}"
        );
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["code"], "missing_api_key", "{response}");
        // The refusal happened before the body, so it is ordinary JSON, not SSE.
        assert!(!response.starts_with("data: "));
    }

    #[tokio::test]
    async fn policy_url_endpoint_denies_localhost() {
        let app = create_app();
        let body = serde_json::json!({
            "url": "http://localhost:8080/admin",
            "trace_id": "trace-policy-url",
            "capability": "NetworkFetch",
            "risk_level": "High"
        })
        .to_string();
        let (status, body) = send_request(app, "POST", "/policy/url", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let decision: deepseek_policy::PolicyDecision = serde_json::from_str(&body).unwrap();
        assert!(!decision.is_allowed());
        assert_eq!(decision.code, deepseek_policy::codes::LOCALHOST_BLOCKED);
        assert!(decision.decision_id.starts_with("pd_"));
        assert_eq!(decision.trace_id.unwrap().0, "trace-policy-url");
    }

    #[tokio::test]
    async fn policy_path_endpoint_denies_parent_traversal() {
        let app = create_app();
        let body =
            serde_json::json!({"root": "/workspace", "requested": "../secret.txt"}).to_string();
        let (status, body) = send_request(app, "POST", "/policy/path", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let decision: deepseek_policy::PolicyDecision = serde_json::from_str(&body).unwrap();
        assert!(!decision.is_allowed());
        assert_eq!(decision.code, deepseek_policy::codes::PATH_TRAVERSAL);
    }

    #[tokio::test]
    async fn policy_capability_endpoint_denies_missing_capability() {
        let app = create_app();
        let body = serde_json::json!({
            "requested": "ShellExec",
            "granted": ["ReadFile"],
            "max_risk": "Critical"
        })
        .to_string();
        let (status, body) = send_request(app, "POST", "/policy/capability", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let decision: deepseek_policy::PolicyDecision = serde_json::from_str(&body).unwrap();
        assert!(!decision.is_allowed());
        assert_eq!(decision.code, deepseek_policy::codes::MISSING_CAPABILITY);
    }

    #[tokio::test]
    async fn policy_endpoint_returns_structured_decision() {
        let app = create_app();
        let body = serde_json::json!({"url": "https://example.com"}).to_string();
        let (status, body) = send_request(app, "POST", "/policy/url", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let decision: deepseek_policy::PolicyDecision = serde_json::from_str(&body).unwrap();
        assert!(decision.is_allowed());
        assert_eq!(decision.code, deepseek_policy::codes::ALLOWED);
        assert!(!decision.decision_id.is_empty());
    }

    #[tokio::test]
    async fn policy_endpoint_rejects_missing_fields_with_stable_code() {
        let app = create_app();
        let (status, body) = send_request(app, "POST", "/policy/url", Some("{}".to_string())).await;
        assert_eq!(status, StatusCode::OK);
        let decision: deepseek_policy::PolicyDecision = serde_json::from_str(&body).unwrap();
        assert!(!decision.is_allowed());
        assert_eq!(
            decision.code,
            deepseek_policy::codes::INVALID_POLICY_REQUEST
        );
    }

    #[tokio::test]
    async fn rag_query_normalize_endpoint_preserves_cjk() {
        let app = create_app();
        let body = serde_json::json!({"query": "  Rust 语言  "}).to_string();
        let (status, body) = send_request(app, "POST", "/rag/query/normalize", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: RagQueryNormalizeResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(response.normalized, "rust 语言");
        assert_eq!(response.tokens, vec!["rust", "语言"]);
    }

    #[tokio::test]
    async fn rag_chunk_score_endpoint_ranks_exact_match() {
        let app = create_app();
        let chunks = vec![
            deepseek_rag::chunk::RagChunk {
                id: "partial".to_string(),
                source: "docs/example.md".to_string(),
                text: "deepseek is a company".to_string(),
                start_line: None,
                end_line: None,
                metadata: deepseek_rag::chunk::ChunkMetadata::default(),
            },
            deepseek_rag::chunk::RagChunk {
                id: "exact".to_string(),
                source: "docs/example.md".to_string(),
                text: "deepseek infra is a project".to_string(),
                start_line: None,
                end_line: None,
                metadata: deepseek_rag::chunk::ChunkMetadata::default(),
            },
        ];
        let body = serde_json::json!({"query": "deepseek infra", "chunks": chunks}).to_string();
        let (status, body) = send_request(app, "POST", "/rag/chunks/score", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: RagChunkScoreResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(response.ranked[0].id, "exact");
        assert!(response.ranked[0].score > response.ranked[1].score);
    }

    #[tokio::test]
    async fn rag_vector_rank_endpoint_returns_stable_best_match() {
        let app = create_app();
        let body = serde_json::json!({
            "query": [1.0, 0.0],
            "candidates": [[0.5, 0.0], [1.0, 0.0], [1.0, 0.0]]
        })
        .to_string();
        let (status, body) = send_request(app, "POST", "/rag/vectors/rank", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: RagVectorRankResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(response.index, Some(1));
        assert_eq!(response.similarity, 1.0);
    }

    #[tokio::test]
    async fn rag_vector_binary_endpoint_matches_json_endpoint() {
        let mut body = Vec::new();
        body.extend_from_slice(deepseek_rag::vector_binary::REQUEST_MAGIC);
        body.extend_from_slice(&2_u32.to_le_bytes());
        body.extend_from_slice(&3_u32.to_le_bytes());
        for value in [1.0_f64, 0.0, 0.5, 0.0, 1.0, 0.0, 1.0, 0.0] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        let (status, content_type, response) = send_bytes(
            create_app(),
            "/rag/vectors/rank-binary",
            deepseek_rag::vector_binary::CONTENT_TYPE,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, deepseek_rag::vector_binary::CONTENT_TYPE);
        assert_eq!(response.len(), deepseek_rag::vector_binary::RESPONSE_BYTES);
        assert_eq!(&response[..8], deepseek_rag::vector_binary::RESPONSE_MAGIC);
        assert_eq!(u32::from_le_bytes(response[8..12].try_into().unwrap()), 1);
        assert_eq!(
            f64::from_le_bytes(response[16..24].try_into().unwrap()),
            1.0
        );
    }

    #[tokio::test]
    async fn rag_vector_binary_endpoint_returns_stable_json_errors() {
        let (status, content_type, response) = send_bytes(
            create_app(),
            "/rag/vectors/rank-binary",
            "application/octet-stream",
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(content_type, "application/json");
        let error: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(error["code"], "invalid_content_type");
    }

    #[tokio::test]
    async fn rag_citation_endpoint_formats_line_range() {
        let app = create_app();
        let body =
            serde_json::json!({"source": "docs/example.md", "start_line": 10, "end_line": 20})
                .to_string();
        let (status, body) = send_request(app, "POST", "/rag/citation/format", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: RagCitationFormatResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(response.citation, "docs/example.md:L10-L20");
    }

    #[tokio::test]
    async fn rag_index_validate_endpoint_rejects_duplicate_ids() {
        let app = create_app();
        let chunks = vec![
            deepseek_rag::chunk::RagChunk {
                id: "a".to_string(),
                source: "docs/example.md".to_string(),
                text: "first".to_string(),
                start_line: None,
                end_line: None,
                metadata: deepseek_rag::chunk::ChunkMetadata::default(),
            },
            deepseek_rag::chunk::RagChunk {
                id: "a".to_string(),
                source: "docs/other.md".to_string(),
                text: "second".to_string(),
                start_line: None,
                end_line: None,
                metadata: deepseek_rag::chunk::ChunkMetadata::default(),
            },
        ];
        let body = serde_json::json!({"chunks": chunks}).to_string();
        let (status, body) = send_request(app, "POST", "/rag/index/validate", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: RagIndexValidateResponse = serde_json::from_str(&body).unwrap();
        assert!(!response.valid);
        assert!(response.error.unwrap().contains("duplicate"));
    }

    #[tokio::test]
    async fn rag_document_prepare_endpoint_uses_character_offsets() {
        let app = create_app();
        let body = serde_json::json!({
            "documentId":"doc-1",
            "text":"中文🚀abc",
            "metadata":{"displayName":"notes.txt","sourceType":"text/plain"},
            "chunking":{"chunkChars":3,"chunkOverlap":1}
        })
        .to_string();
        let (status, body) = send_request(app, "POST", "/rag/documents/prepare", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["chunks"][0]["text"], "中文🚀");
        assert_eq!(response["chunks"][1]["start"], 2);
        assert_eq!(response["document"]["characterCount"], 6);
    }

    #[tokio::test]
    async fn rag_document_prepare_endpoint_rejects_sensitive_metadata() {
        let app = create_app();
        let body = serde_json::json!({
            "documentId":"doc-1",
            "text":"already parsed",
            "metadata":{"absolutePath":"/tmp/secret"},
            "chunking":{"chunkChars":6000,"chunkOverlap":400}
        })
        .to_string();
        let (status, body) = send_request(app, "POST", "/rag/documents/prepare", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["code"], "invalid_metadata");
    }

    #[tokio::test]
    async fn native_auxiliary_stores_refuse_writes_unless_python_disabled() {
        async fn post_json(uri: &str, body: &str) -> (StatusCode, String) {
            let request = Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .header("Content-Length", body.len().to_string())
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = create_app().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }

        let _env = EnvLock::acquire();
        let cache_payload = json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": "Native auxiliary store test prompt"}]
        });
        let usage = json!({"prompt_tokens": 100, "completion_tokens": 25});

        {
            let guard = EnvGuard::with(&[("DEEPSEEK_RUNTIME_MODE", "")]);
            let root = guard._root.path();
            let assembly = assembly_env::NativeAssembly::with_root(root.to_path_buf());
            assert!(
                trace_writer::record_complete_trace(
                    root,
                    trace_writer::TraceRecordInput {
                        kind: "chat",
                        title: "chat:deepseek-v4-pro",
                        status: "completed",
                        duration_ms: 5,
                        metadata: &json!({"model": "deepseek-v4-pro"}),
                        span_name: "chat.completions",
                        span_kind: "deepseek_api",
                        input: &json!({"model": "deepseek-v4-pro"}),
                        output: &json!({"ok": true}),
                        error: "",
                    },
                )
                .is_none()
            );
            assert!(!root.join(".traces").exists());

            gateway_resiliency::record_dead_letter(
                root,
                true,
                500,
                gateway_resiliency::DeadLetterInput {
                    kind: "deepseek_json",
                    key: "k",
                    reason: "retry_exhausted",
                    attempts: 1,
                    priority: 0,
                    detail: "",
                },
            );
            assert!(!root.join(".scheduler").exists());

            assert!(
                chat_ndjson::record_turn_spend(
                    &assembly,
                    &json!({}),
                    "deepseek-v4-pro",
                    &usage,
                    1,
                    0,
                )
                .is_none()
            );
            assert!(!root.join(".budget").exists());

            assert!(
                semantic_cache::store(
                    root,
                    &cache_payload,
                    &cache_payload,
                    "deepseek-v4-pro",
                    "Detailed native auxiliary store response text for verification.",
                    "",
                    &usage,
                    false,
                )
                .is_none()
            );
            assert!(semantic_cache::lookup(root, &cache_payload, &cache_payload).is_none());
            assert!(!root.join(".semantic-cache").exists());
            assert_eq!(background_workers::recover_scheduler_orphans(root), 0);
            assert_eq!(backup_drain_routes::process_pending_drains(root, 4), 0);

            {
                use std::io::Write;
                let stale_mtime =
                    std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86_400);
                for rel in [".file-cache/old.json", ".search-cache/old.json"] {
                    let path = root.join(rel);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let mut file = std::fs::File::create(&path).unwrap();
                    file.write_all(b"{}").unwrap();
                    file.flush().unwrap();
                    file.set_modified(stale_mtime).unwrap();
                }
            }
            assert!(!background_workers::run_cache_cleanup_once(root));
            assert!(root.join(".file-cache/old.json").is_file());
            assert!(root.join(".search-cache/old.json").is_file());

            let (status, resp) = post_json("/api/semantic-cache", r#"{"action":"clear"}"#).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let error: serde_json::Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(error["code"], "NATIVE_SEMANTIC_CACHE_WRITE_NOT_OWNED");
        }

        {
            let guard = EnvGuard::with(&[("DEEPSEEK_RUNTIME_MODE", "python_disabled")]);
            let root = guard._root.path();
            let assembly = assembly_env::NativeAssembly::with_root(root.to_path_buf());
            assert!(
                trace_writer::record_complete_trace(
                    root,
                    trace_writer::TraceRecordInput {
                        kind: "chat",
                        title: "chat:deepseek-v4-pro",
                        status: "completed",
                        duration_ms: 5,
                        metadata: &json!({"model": "deepseek-v4-pro"}),
                        span_name: "chat.completions",
                        span_kind: "deepseek_api",
                        input: &json!({"model": "deepseek-v4-pro"}),
                        output: &json!({"ok": true}),
                        error: "",
                    },
                )
                .is_some()
            );
            assert!(root.join(".traces/traces.sqlite3").is_file());

            gateway_resiliency::record_dead_letter(
                root,
                true,
                500,
                gateway_resiliency::DeadLetterInput {
                    kind: "deepseek_json",
                    key: "k",
                    reason: "retry_exhausted",
                    attempts: 1,
                    priority: 0,
                    detail: "",
                },
            );
            assert!(root.join(".scheduler/scheduler.sqlite3").is_file());

            assert!(
                chat_ndjson::record_turn_spend(
                    &assembly,
                    &json!({}),
                    "deepseek-v4-pro",
                    &usage,
                    1,
                    0,
                )
                .is_some()
            );
            assert!(root.join(".budget").is_dir());

            let stored = semantic_cache::store(
                root,
                &cache_payload,
                &cache_payload,
                "deepseek-v4-pro",
                "Detailed native auxiliary store response text for verification.",
                "",
                &usage,
                false,
            )
            .expect("semantic cache store returns diagnostics");
            assert_eq!(stored["stored"], json!(true));
            assert!(root.join(".semantic-cache/cache.sqlite3").is_file());
            assert!(
                semantic_cache::lookup(root, &cache_payload, &cache_payload)
                    .and_then(|outcome| outcome.hit)
                    .is_some()
            );

            let (status, resp) = post_json("/api/semantic-cache", r#"{"action":"clear"}"#).await;
            assert_eq!(status, StatusCode::OK);
            let cleared: serde_json::Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(cleared["ok"], json!(true));

            {
                use std::io::Write;
                let stale_mtime =
                    std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86_400);
                for rel in [".file-cache/old.json", ".search-cache/old.json"] {
                    let path = root.join(rel);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let mut file = std::fs::File::create(&path).unwrap();
                    file.write_all(b"{}").unwrap();
                    file.flush().unwrap();
                    file.set_modified(stale_mtime).unwrap();
                }
            }
            assert!(background_workers::run_cache_cleanup_once(root));
            assert!(!root.join(".file-cache/old.json").exists());
            assert!(!root.join(".search-cache/old.json").exists());
        }
    }
}

#[cfg(test)]
mod public_ocr_config_tests {
    use super::*;

    #[test]
    fn public_ocr_retains_modes_defaults_and_environment_bool_semantics() {
        for (enabled, expected) in [
            ("1", true),
            (" TRUE ", true),
            ("yes", true),
            ("on", true),
            ("0", false),
            ("false", false),
            ("", false),
            ("invalid", false),
        ] {
            for (mode, wanted) in [
                ("fast", "fast"),
                (" quality ", "quality"),
                ("BALANCED", "balanced"),
                ("invalid", "balanced"),
                ("", "balanced"),
            ] {
                assert_eq!(
                    public_ocr_config(enabled, mode),
                    json!({"enabled":expected,"mode":wanted,"localOnly":false})
                );
            }
        }
    }
}

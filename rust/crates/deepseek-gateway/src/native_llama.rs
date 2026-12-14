//! Chat with an explicitly configured native llama-server on this host.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::{
    Json,
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use deepseek_policy::chat_stream_events::{
    ChatEvent, ChatStreamAccumulator, STREAM_MEDIA_TYPE, encode_stream_event,
};
use deepseek_policy::context_engine::{
    ContextEngineSettings, available_input_tokens, estimate_message_tokens,
};
use futures_util::{Stream, StreamExt, TryStreamExt};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::chat_execution::{UpstreamTurn, turn_from_payload};
use crate::chat_stream::{UpstreamDelta, decode_event, sse_headers};
use crate::chat_telemetry::{ChatTrace, completion_headers, scope_payload};
use crate::native_rag::{AttachedRag, attach_chat_context};
use crate::semantic_cache::{self, CacheHit, CacheLookupOutcome};

const MODEL_PREFIX: &str = "llama/";
const HEALTH_TIMEOUT: Duration = Duration::from_millis(800);
const PROBE_BYTES: usize = 64 * 1024;
const COMPLETION_BYTES: usize = 8 * 1024 * 1024;
const MAX_OUTPUT_TOKENS: u64 = 16_384;

struct LocalError {
    status: StatusCode,
    kind: &'static str,
    code: &'static str,
    message: &'static str,
}

impl LocalError {
    fn openai(self) -> (StatusCode, Json<Value>) {
        (
            self.status,
            Json(json!({"error": {"type": self.kind, "code": self.code, "message": self.message}})),
        )
    }

    fn workbench(self) -> Response {
        (
            self.status,
            Json(json!({"error": self.message, "code": self.code})),
        )
            .into_response()
    }
}

struct LlamaServer {
    origin: Url,
    model: String,
    model_sha256: Option<String>,
    context_tokens: Option<i64>,
    token: Option<String>,
    client: Client,
    timeout: Duration,
}

impl LlamaServer {
    fn valid_alias(model: &str) -> bool {
        let Some(alias) = model.strip_prefix(MODEL_PREFIX) else {
            return false;
        };
        !alias.is_empty()
            && alias.len() <= 120
            && alias
                .bytes()
                .all(|character| character.is_ascii_alphanumeric() || b"._-".contains(&character))
    }

    fn build_client() -> Option<Client> {
        Client::builder()
            .connect_timeout(HEALTH_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()
    }

    fn from_env() -> Option<Self> {
        if !crate::scheduler_routes::env_bool("EDGE_INFERENCE_ENABLED", false)
            || crate::edge_status_routes::configured_provider() != "llama_server"
        {
            return None;
        }

        let origin = loopback_origin(&std::env::var("EDGE_LLAMA_BASE_URL").ok()?)?;
        let model = std::env::var("EDGE_MODEL_NAME").ok()?.trim().to_string();
        if !Self::valid_alias(&model) {
            return None;
        }
        let token = std::env::var("EDGE_LLAMA_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        let seconds = std::env::var("EDGE_LLAMA_TIMEOUT_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (1..=600).contains(value))
            .unwrap_or(120);
        let client = Self::build_client()?;
        Some(Self {
            origin,
            model,
            context_tokens: configured_context_tokens(),
            model_sha256: std::env::var("EDGE_MODEL_SHA256")
                .ok()
                .filter(|value| {
                    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .map(|value| value.to_ascii_lowercase()),
            token,
            client,
            timeout: Duration::from_secs(seconds),
        })
    }

    fn all_from_env() -> Vec<Self> {
        if !crate::scheduler_routes::env_bool("EDGE_INFERENCE_ENABLED", false)
            || crate::edge_status_routes::configured_provider() != "llama_server"
        {
            return Vec::new();
        }
        let mut servers = Vec::new();
        if let Some(primary) = Self::from_env() {
            servers.push(primary);
        }
        let raw = std::env::var("EDGE_LOCAL_MODELS").unwrap_or_default();
        if let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&raw) {
            for entry in entries.into_iter().take(8) {
                let Some(model) = entry["alias"]
                    .as_str()
                    .map(str::trim)
                    .filter(|alias| Self::valid_alias(alias))
                else {
                    continue;
                };
                if servers.iter().any(|existing| existing.model == model) {
                    continue;
                }
                let Some(origin) = entry["baseUrl"].as_str().and_then(loopback_origin) else {
                    continue;
                };
                let Some(client) = Self::build_client() else {
                    continue;
                };
                let context_tokens = entry["contextTokens"]
                    .as_i64()
                    .filter(|tokens| (512..=65_536).contains(tokens));
                let model_sha256 = entry["sha256"]
                    .as_str()
                    .filter(|value| {
                        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .map(|value| value.to_ascii_lowercase());
                let token = entry["token"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let seconds = entry["timeoutSeconds"]
                    .as_u64()
                    .filter(|value| (1..=600).contains(value))
                    .unwrap_or(120);
                servers.push(Self {
                    origin,
                    model: model.to_string(),
                    context_tokens,
                    model_sha256,
                    token,
                    client,
                    timeout: Duration::from_secs(seconds),
                });
            }
        }
        servers
    }

    fn for_model(requested: Option<&str>) -> Result<Self, LocalError> {
        let servers = Self::all_from_env();
        if servers.is_empty() {
            return Err(local_unavailable());
        }
        if let Some(model) = requested.filter(|m| m.starts_with(MODEL_PREFIX)) {
            return servers
                .into_iter()
                .find(|server| server.model == model)
                .ok_or(LocalError {
                    status: StatusCode::NOT_FOUND,
                    kind: "invalid_request_error",
                    code: "model_not_found",
                    message: "The requested local model is not configured",
                });
        }
        Ok(servers.into_iter().next().expect("non-empty servers"))
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.origin.clone();
        url.set_path(path);
        url
    }

    fn authenticate(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn probe(&self, path: &str) -> Option<Value> {
        let request = self.client.get(self.endpoint(path)).timeout(HEALTH_TIMEOUT);
        read_json(self.authenticate(request).send().await.ok()?, PROBE_BYTES).await
    }

    async fn ready(&self) -> bool {
        if self
            .probe("/health")
            .await
            .as_ref()
            .and_then(|v| v["status"].as_str())
            != Some("ok")
        {
            return false;
        }
        self.probe("/v1/models")
            .await
            .and_then(|value| {
                value["data"].as_array().map(|models| {
                    models
                        .iter()
                        .any(|model| model["id"].as_str() == Some(self.model.as_str()))
                })
            })
            .unwrap_or(false)
    }

    async fn open_chat(&self, payload: &Value) -> Result<reqwest::Response, LocalError> {
        if !self.ready().await {
            return Err(local_unavailable());
        }
        let streaming = payload["stream"] == true;
        let request = self
            .client
            .post(self.endpoint("/v1/chat/completions"))
            .timeout(self.timeout)
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::ACCEPT,
                if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .body(payload.to_string());
        let response = self
            .authenticate(request)
            .send()
            .await
            .map_err(|_| local_unavailable())?;
        if !response.status().is_success() {
            return Err(local_unavailable());
        }

        if streaming {
            let event_stream = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
            if !event_stream {
                return Err(malformed_response());
            }
        }
        Ok(response)
    }

    async fn read_completion(
        &self,
        response: reqwest::Response,
    ) -> Result<(Value, UpstreamTurn), LocalError> {
        let body = read_json(response, COMPLETION_BYTES)
            .await
            .ok_or_else(malformed_response)?;
        let turn = turn_from_payload(&body).map_err(|_| malformed_response())?;
        if turn.model != self.model || (turn.content().is_empty() && turn.tool_calls().is_empty()) {
            return Err(malformed_response());
        }
        Ok((body, turn))
    }

    fn check_model(&self, body: &Value) -> Result<(), LocalError> {
        if body["model"].as_str() != Some(self.model.as_str()) {
            return Err(LocalError {
                status: StatusCode::NOT_FOUND,
                kind: "invalid_request_error",
                code: "model_not_found",
                message: "The requested local model is not configured",
            });
        }
        Ok(())
    }
}

pub(crate) fn loopback_origin(text: &str) -> Option<Url> {
    let mut url = Url::parse(text).ok()?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return None;
    }
    if url.host_str() == Some("localhost") {
        // Keep the request on loopback even with an unusual resolver configuration.
        url.set_host(Some("127.0.0.1")).ok()?;
    }
    let ip = url
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .ok()?;
    ip.is_loopback().then_some(url)
}

fn configured_context_tokens() -> Option<i64> {
    std::env::var("EDGE_CONTEXT_TOKENS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|tokens| (512..=65_536).contains(tokens))
}

fn prepare_payload(
    body: &Value,
    model: &str,
    context_tokens: Option<i64>,
) -> Result<Value, LocalError> {
    let messages = body["messages"]
        .as_array()
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| invalid_request("messages must be a non-empty array"))?;
    if ["functions", "function_call"]
        .iter()
        .any(|key| body.get(*key).is_some_and(|value| !value.is_null()))
    {
        return Err(invalid_request("This local model accepts chat completions"));
    }
    let tools =
        crate::provider_protocol::parse_tools(body.get("tools")).map_err(invalid_request)?;
    let tool_choice = crate::provider_protocol::parse_tool_choice(body.get("tool_choice"))
        .map_err(invalid_request)?;
    let response_format =
        crate::provider_protocol::parse_response_format(body.get("response_format"))
            .map_err(invalid_request)?;
    let messages = messages
        .iter()
        .map(|message| match message["role"].as_str() {
            Some(role @ ("system" | "user" | "assistant")) => {
                let has_tool_calls = role == "assistant"
                    && message["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty());
                let content = if let Some(text) = message["content"].as_str() {
                    text.to_string()
                } else if message["content"].is_null() && has_tool_calls {
                    String::new()
                } else if let Some(parts) = message["content"].as_array() {
                    let mut text = String::new();
                    for part in parts {
                        if part["type"] != "text" {
                            return Err(invalid_request(
                                "Local messages must have a supported role and text content",
                            ));
                        }
                        text.push_str(part["text"].as_str().ok_or_else(|| {
                            invalid_request(
                                "Local messages must have a supported role and text content",
                            )
                        })?);
                    }
                    text
                } else {
                    return Err(invalid_request(
                        "Local messages must have a supported role and text content",
                    ));
                };
                let mut normalized = json!({ "role": role, "content": content });
                if has_tool_calls {
                    normalized["tool_calls"] = message["tool_calls"].clone();
                }
                Ok(normalized)
            }
            Some("tool") => {
                let call_id = message["tool_call_id"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| invalid_request("A tool message requires tool_call_id"))?;
                let content = message["content"]
                    .as_str()
                    .ok_or_else(|| invalid_request("A tool message must contain text content"))?;
                Ok(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content,
                }))
            }
            _ => Err(invalid_request(
                "Local messages must have a supported role and text content",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !messages.iter().any(|message| {
        message["role"] == "user" && !message["content"].as_str().unwrap_or("").trim().is_empty()
    }) {
        return Err(invalid_request("A non-empty user message is required"));
    }
    let messages =
        crate::provider_protocol::apply_summary(messages, body).map_err(invalid_request)?;
    let stream = match body.get("stream").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid_request("stream must be a boolean"))?,
        None => false,
    };
    let limit = std::env::var("EDGE_MAX_TOKENS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (1..=MAX_OUTPUT_TOKENS).contains(value))
        .unwrap_or(1024);
    let max_tokens = match body
        .get("max_completion_tokens")
        .filter(|value| !value.is_null())
        .or_else(|| body.get("max_tokens").filter(|value| !value.is_null()))
    {
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=limit).contains(value))
            .ok_or_else(|| invalid_request("max_tokens exceeds the configured local limit"))?,
        None => context_tokens.map_or(limit, |window| limit.min(window as u64 / 2)),
    };
    let mut payload = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
        "max_tokens": max_tokens
    });
    if !tools.is_empty() {
        payload["tools"] = Value::Array(
            tools
                .iter()
                .map(crate::provider_protocol::FunctionTool::chat_wire)
                .collect(),
        );
    }
    if let Some(choice) = &tool_choice {
        payload["tool_choice"] = choice.chat_wire();
    }
    if let Some(format) = &response_format {
        payload["response_format"] = format.chat_wire();
    }
    for (key, max) in [("temperature", 2.0), ("top_p", 1.0)] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            let number = value
                .as_f64()
                .filter(|value| (0.0..=max).contains(value))
                .ok_or_else(|| invalid_request("Invalid generation settings"))?;
            payload[key] = json!(number);
        }
    }
    if stream && body["stream_options"]["include_usage"] == true {
        payload["stream_options"] = json!({"include_usage": true});
    }
    Ok(payload)
}

fn fit_context_window(payload: &mut Value, window: Option<i64>) -> Result<usize, LocalError> {
    let Some(window) = window else {
        return Ok(0);
    };
    let settings = ContextEngineSettings {
        default_context_window: window,
        reserve_output_tokens: payload["max_tokens"].as_i64().expect("bounded output size"),
        ..ContextEngineSettings::default()
    };
    let available = available_input_tokens(None, &settings);
    let messages = payload["messages"]
        .as_array_mut()
        .expect("validated messages");
    let mut used: i64 = messages.iter().map(estimate_message_tokens).sum();
    if used <= available {
        return Ok(0);
    }
    let last_user = messages
        .iter()
        .rposition(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .expect("validated user message");
    // Drop complete older turns while retaining every system message in order.
    let keep_from = messages[..=last_user]
        .iter()
        .position(|message| {
            if message["role"] == "user" && used <= available {
                return true;
            }
            if message["role"] != "system" {
                used -= estimate_message_tokens(message);
            }
            false
        })
        .ok_or(LocalError {
            status: StatusCode::BAD_REQUEST,
            kind: "invalid_request_error",
            code: "context_length_exceeded",
            message: "The latest turn and system messages exceed the local model context window",
        })?;
    let before = messages.len();
    let mut index = 0;
    messages.retain(|message| {
        let keep = index >= keep_from || message["role"] == "system";
        index += 1;
        keep
    });
    Ok(before - messages.len())
}

pub(crate) fn bounded_body(
    response: reqwest::Response,
    mut remaining: usize,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> {
    response.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| std::io::Error::other("Local model response exceeded its limit"))?;
        Ok(chunk)
    })
}

pub(crate) async fn read_json(response: reqwest::Response, limit: usize) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    let body = bounded_body(response, limit)
        .try_fold(Vec::new(), |mut body, chunk| async move {
            body.extend_from_slice(&chunk);
            Ok(body)
        })
        .await
        .ok()?;
    serde_json::from_slice(&body).ok()
}

fn invalid_request(message: &'static str) -> LocalError {
    LocalError {
        status: StatusCode::BAD_REQUEST,
        kind: "invalid_request_error",
        code: "invalid_payload",
        message,
    }
}

fn local_unavailable() -> LocalError {
    LocalError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        kind: "upstream_error",
        code: "LOCAL_MODEL_UNAVAILABLE",
        message: "The configured local model is unavailable",
    }
}

fn malformed_response() -> LocalError {
    LocalError {
        status: StatusCode::BAD_GATEWAY,
        kind: "upstream_error",
        code: "LOCAL_MODEL_BAD_RESPONSE",
        message: "The local model returned an invalid completion",
    }
}

fn retrieval_error(error: deepseek_policy::app_error::AppError) -> LocalError {
    let message = if error.code == "LOCAL_RAG_REINDEX_REQUIRED" {
        "Reindex the workspace with the configured local embedding model"
    } else {
        "The local workspace index is unavailable"
    };
    LocalError {
        status: StatusCode::from_u16(error.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        kind: "local_retrieval_error",
        code: error.code,
        message,
    }
}

pub(crate) fn requests_local_model(model: Option<&Value>) -> bool {
    model
        .and_then(Value::as_str)
        .is_some_and(|model| model.starts_with(MODEL_PREFIX))
}

pub(crate) async fn model_health() -> Option<(String, bool)> {
    let server = LlamaServer::all_from_env().into_iter().next()?;
    let ready = server.ready().await;
    Some((server.model, ready))
}

pub(crate) async fn available_models() -> Vec<String> {
    let mut ready = Vec::new();
    for server in LlamaServer::all_from_env() {
        if server.ready().await {
            ready.push(server.model);
        }
    }
    ready
}

pub(crate) fn configured_model() -> Option<String> {
    LlamaServer::all_from_env()
        .into_iter()
        .next()
        .map(|server| server.model)
}

pub(crate) fn configured_models() -> Vec<String> {
    LlamaServer::all_from_env()
        .into_iter()
        .map(|server| server.model)
        .collect()
}

pub(crate) fn supports_request(body: &Value, model: &str) -> bool {
    let window = LlamaServer::for_model(Some(model))
        .ok()
        .and_then(|server| server.context_tokens)
        .or_else(configured_context_tokens);
    prepare_payload(body, model, window)
        .and_then(|mut payload| fit_context_window(&mut payload, window))
        .is_ok()
}

pub(crate) async fn can_route_workbench(body: &Value) -> bool {
    let Ok(server) = LlamaServer::for_model(body["model"].as_str()) else {
        return false;
    };
    prepare_workbench_payload(body, &server.model, server.context_tokens)
        .and_then(|mut payload| fit_context_window(&mut payload, server.context_tokens))
        .is_ok()
        && server.ready().await
}

pub(crate) async fn complete_agent_text(
    model: &str,
    messages: Vec<Value>,
) -> Result<String, String> {
    complete_text(&json!({"model": model, "messages": messages, "temperature": 0}))
        .await
        .map(|turn| turn.content())
        .map_err(|error| error.code.to_string())
}

pub(crate) async fn complete_text(
    body: &Value,
) -> Result<UpstreamTurn, deepseek_policy::app_error::AppError> {
    async fn complete(body: &Value) -> Result<UpstreamTurn, LocalError> {
        let server = LlamaServer::for_model(body["model"].as_str())?;
        server.check_model(body)?;
        let mut payload = prepare_payload(body, &server.model, server.context_tokens)?;
        if payload["stream"] == true {
            return Err(invalid_request(
                "This operation requires a complete response",
            ));
        }
        fit_context_window(&mut payload, server.context_tokens)?;
        let response = server.open_chat(&payload).await?;
        let (_, turn) = server.read_completion(response).await?;
        if turn.content().trim().is_empty() {
            return Err(malformed_response());
        }
        Ok(turn)
    }

    complete(body)
        .await
        .map_err(|error| deepseek_policy::app_error::AppError {
            status: error.status.as_u16(),
            code: error.code,
            message: error.message.to_string(),
        })
}

struct LocalRun {
    root: PathBuf,
    model: String,
    trace: ChatTrace,
    scope: Value,
    prompt: Value,
    cache: Option<Value>,
}

impl LocalRun {
    fn new(
        root: &Path,
        server: &LlamaServer,
        raw: &Value,
        prompt: Value,
        rag: Option<&AttachedRag>,
    ) -> Self {
        let scope = scope_payload(raw);
        let cache_eligible = prompt["tools"].is_null()
            && prompt["response_format"].is_null()
            && prompt["messages"].as_array().is_none_or(|msgs| {
                msgs.iter()
                    .all(|m| m["role"] != "tool" && m["tool_calls"].is_null())
            });
        let cache = server
            .model_sha256
            .as_ref()
            .filter(|_| cache_eligible && crate::native_embeddings::selected())
            .map(|sha256| {
                let scope = json!({
                    "origin": server.origin.as_str(),
                    "model": server.model,
                    "sha256": sha256,
                    "context_tokens": server.context_tokens,
                    "scope": scope,
                    "passages": rag.map(|selection| &selection.fingerprint),
                    "max_tokens": prompt["max_tokens"],
                    "temperature": prompt["temperature"],
                    "top_p": prompt["top_p"],
                });
                let digest =
                    crate::rag_action_routes::blake2b_hex(scope.to_string().as_bytes(), 16);
                json!({
                    "memoryScope": format!("llama_server:{digest}"),
                    "semanticCacheEnabled": raw["semanticCacheEnabled"] != false,
                })
            });
        Self {
            root: root.to_path_buf(),
            model: server.model.clone(),
            trace: ChatTrace::new(
                root,
                &server.model,
                prompt["stream"] == true,
                "local_model_provider",
            ),
            scope,
            prompt,
            cache,
        }
    }

    async fn lookup(&self) -> Option<CacheLookupOutcome> {
        semantic_cache::lookup_turn(&self.root, self.cache.as_ref()?, &self.prompt).await
    }

    async fn finish(
        self,
        content: String,
        reasoning: String,
        usage: Value,
        cacheable: bool,
        hit: bool,
    ) -> (Option<String>, Option<Value>) {
        tokio::task::spawn_blocking(move || {
            let mut stored = None;
            if !hit {
                if let Ok(assembly) = crate::assembly_env::NativeAssembly::from_env() {
                    crate::chat_ndjson::record_turn_spend(
                        &assembly,
                        &self.scope,
                        &self.model,
                        &usage,
                        0,
                        0,
                    );
                }
                if let Some(cache) = self.cache.filter(|_| cacheable) {
                    stored = semantic_cache::store(
                        &self.root,
                        &cache,
                        &self.prompt,
                        &self.model,
                        &content,
                        &reasoning,
                        &usage,
                        false,
                    );
                }
            }
            let trace = self.trace.finish(&json!({"usage": usage}), hit, "");
            (trace, stored)
        })
        .await
        .unwrap_or_default()
    }
}

fn update_diagnostics(diagnostics: &mut Value, trace: Option<String>, stored: Option<Value>) {
    if let Some(trace) = trace {
        diagnostics["traceId"] = json!(trace);
    }
    if let Some(stored) = stored {
        diagnostics["semanticCache"] =
            semantic_cache::merge_diagnostics(diagnostics.get("semanticCache"), &stored);
    }
}

fn cache_usage() -> Value {
    json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})
}

fn cached_sdk_response(hit: &CacheHit, streaming: bool, include_usage: bool) -> Response {
    let created = crate::now_unix_seconds();
    if streaming {
        return sdk_stream_headers(crate::chat_stream::cached_stream_response(
            hit,
            created,
            include_usage,
        ));
    }
    let mut message = json!({"role": "assistant", "content": hit.content});
    if !hit.reasoning.is_empty() {
        message["reasoning_content"] = json!(hit.reasoning);
    }
    Json(json!({
        "id": hit.id, "object": "chat.completion", "created": created, "model": hit.model,
        "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
        "usage": cache_usage(),
    }))
    .into_response()
}

pub(crate) async fn chat_completion(body: &Value) -> Result<Response, (StatusCode, Json<Value>)> {
    async fn complete(body: &Value) -> Result<Response, LocalError> {
        let server = LlamaServer::for_model(body["model"].as_str())?;
        server.check_model(body)?;
        let root = crate::data_routes::workspace_root();
        let mut payload = prepare_payload(body, &server.model, server.context_tokens)?;
        let prompt = payload.clone();
        let rag = attach_chat_context(&root, body, &mut payload)
            .await
            .map_err(retrieval_error)?;
        let dropped = fit_context_window(&mut payload, server.context_tokens)?;
        let run = LocalRun::new(&root, &server, body, prompt, rag.as_ref());
        let lookup = run.lookup().await;
        let cache_miss = lookup.as_ref().map(|_| false);
        let streaming = payload["stream"] == true;
        if let Some(hit) = lookup.and_then(|outcome| outcome.hit) {
            let response = cached_sdk_response(
                &hit,
                streaming,
                payload["stream_options"]["include_usage"] == true,
            );
            let (trace, _) = run
                .finish(String::new(), String::new(), cache_usage(), false, true)
                .await;
            return Ok(completion_headers(response, trace, Some(true), dropped));
        }
        let response = server.open_chat(&payload).await?;
        if streaming {
            let trace = run.trace.id();
            return Ok(completion_headers(
                local_stream(response, run, None),
                trace,
                cache_miss,
                dropped,
            ));
        }
        let (body, turn) = server.read_completion(response).await?;
        let cacheable =
            turn.finish_reason.as_deref() == Some("stop") && turn.tool_calls().is_empty();
        let (trace, _) = run
            .finish(
                turn.content(),
                turn.reasoning_content(),
                turn.usage,
                cacheable,
                false,
            )
            .await;
        Ok(completion_headers(
            Json(body).into_response(),
            trace,
            cache_miss,
            dropped,
        ))
    }

    complete(body).await.map_err(LocalError::openai)
}

pub(crate) async fn workbench_chat(body: &Value, root: &Path) -> Response {
    async fn complete(body: &Value, root: &Path) -> Result<Response, LocalError> {
        let server = LlamaServer::for_model(body["model"].as_str())?;
        if requests_local_model(body.get("model")) {
            server.check_model(body)?;
        }
        let mut payload = prepare_workbench_payload(body, &server.model, server.context_tokens)?;
        let prompt = payload.clone();
        let mut diagnostics = json!({"provider": "llama_server"});
        let rag = attach_chat_context(root, body, &mut payload)
            .await
            .map_err(retrieval_error)?;
        let dropped = fit_context_window(&mut payload, server.context_tokens)?;
        if dropped > 0 {
            diagnostics["contextManager"] =
                json!({"slidingWindowApplied": true, "droppedMessages": dropped});
        }
        let run = LocalRun::new(root, &server, body, prompt, rag.as_ref());
        if let Some(rag) = rag {
            diagnostics["localRag"] = rag.diagnostics;
        }
        let streaming = payload["stream"] == true;
        if let Some(outcome) = run.lookup().await {
            diagnostics["semanticCache"] = outcome.diagnostics;
            if let Some(hit) = outcome.hit {
                let (trace, _) = run
                    .finish(String::new(), String::new(), cache_usage(), false, true)
                    .await;
                update_diagnostics(&mut diagnostics, trace, None);
                return Ok(cached_workbench_response(hit, streaming, diagnostics));
            }
        }
        let response = server.open_chat(&payload).await?;
        if streaming {
            return Ok(local_stream(response, run, Some(diagnostics)));
        }
        let (_, turn) = server.read_completion(response).await?;
        let content = turn.content();
        let reasoning = turn.reasoning_content();
        let cacheable =
            turn.finish_reason.as_deref() == Some("stop") && turn.tool_calls().is_empty();
        let (trace, stored) = run
            .finish(
                content.clone(),
                reasoning.clone(),
                turn.usage.clone(),
                cacheable,
                false,
            )
            .await;
        update_diagnostics(&mut diagnostics, trace, stored);
        Ok(Json(json!({
            "id": turn.id,
            "model": turn.model,
            "content": content,
            "reasoning": reasoning,
            "usage": turn.usage,
            "diagnostics": diagnostics,
        }))
        .into_response())
    }

    complete(body, root)
        .await
        .unwrap_or_else(LocalError::workbench)
}

fn prepare_workbench_payload(
    body: &Value,
    model: &str,
    context_tokens: Option<i64>,
) -> Result<Value, LocalError> {
    let mut payload = prepare_payload(body, model, context_tokens)?;
    let has_attachments = body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["attachments"]
                .as_array()
                .is_some_and(|files| !files.is_empty())
        })
    });
    if has_attachments
        || ["agentMode", "memoryEnabled", "searchEnabled"]
            .iter()
            .any(|key| body[*key] == true)
        || matches!(body["searchMode"].as_str(), Some("on" | "force"))
    {
        return Err(invalid_request(
            "Local chat accepts text without attachments, memory, web search or agents",
        ));
    }
    let messages = payload["messages"]
        .as_array_mut()
        .expect("validated messages");
    for key in ["continuationContext", "systemPrompt"] {
        if let Some(content) = body[key]
            .as_str()
            .filter(|content| !content.trim().is_empty())
        {
            messages.insert(0, json!({"role": "system", "content": content}));
        }
    }
    Ok(payload)
}

fn cached_workbench_response(hit: CacheHit, streaming: bool, diagnostics: Value) -> Response {
    if !streaming {
        return Json(json!({
            "id": hit.id, "model": hit.model, "content": hit.content, "reasoning": hit.reasoning,
            "usage": cache_usage(), "diagnostics": diagnostics,
        }))
        .into_response();
    }
    let mut accumulator = ChatStreamAccumulator::new();
    accumulator.observe_id(Some(&json!(hit.id)));
    accumulator.observe_model(Some(&json!(hit.model)));
    accumulator.observe_usage(Some(&cache_usage()));
    let mut output = Vec::new();
    if !hit.reasoning.is_empty() {
        output.extend(encode_stream_event(
            &accumulator.reasoning_delta(&hit.reasoning),
        ));
    }
    output.extend(encode_stream_event(
        &accumulator.content_delta(&hit.content),
    ));
    output.extend(encode_stream_event(&accumulator.done(diagnostics)));
    ndjson_response(Body::from(output))
}

fn local_stream(
    response: reqwest::Response,
    run: LocalRun,
    diagnostics: Option<Value>,
) -> Response {
    let workbench = diagnostics.is_some();
    let stream = async_stream::stream! {
        let received = bounded_body(response, COMPLETION_BYTES);
        futures_util::pin_mut!(received);
        let model = run.model.clone();
        let mut run = Some(run);
        let mut pending = Vec::new();
        let mut event_name = String::new();
        let mut accumulator = ChatStreamAccumulator::new();
        accumulator.observe_model(Some(&json!(model)));
        let mut saw_model = false;
        let mut saw_tool_calls = false;
        let mut final_usage = None;
        let mut stopped = false;
        let mut complete_json = true;
        'stream: while let Some(chunk) = received.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    if !workbench {
                        yield Err(error);
                    }
                    break;
                }
            };
            if run.is_some() {
                pending.extend_from_slice(&chunk);
            }
            'parse: while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=newline).collect();
                let Ok(line) = std::str::from_utf8(&line) else {
                    if workbench {
                        break 'stream;
                    }
                    if let Some(failed) = run.take() {
                        failed.trace.record(Value::Null, false, "Invalid local stream encoding".into()).await;
                    }
                    pending.clear();
                    break;
                };
                let deltas = decode_event(line, &mut event_name);
                complete_json &= !deltas.is_empty() || !line.starts_with("data:");
                for delta in deltas {
                    match delta {
                        UpstreamDelta::Content(text) => {
                            let event = accumulator.content_delta(&text);
                            if workbench {
                                yield Ok(Bytes::from(encode_stream_event(&event)));
                            }
                        }
                        UpstreamDelta::Reasoning(text) => {
                            let event = accumulator.reasoning_delta(&text);
                            if workbench {
                                yield Ok(Bytes::from(encode_stream_event(&event)));
                            }
                        }
                        UpstreamDelta::ResponseId(id) => accumulator.observe_id(Some(&json!(id))),
                        UpstreamDelta::Model(name) if name == model => saw_model = true,
                        UpstreamDelta::Usage(usage) => final_usage = Some(usage),
                        UpstreamDelta::FinishReason(reason) => {
                            stopped = reason == "stop";
                            accumulator.observe_finish_reason(Some(&json!(reason)));
                        }
                        UpstreamDelta::ToolCalls(_) if !workbench => {
                            saw_tool_calls = true;
                        }
                        UpstreamDelta::Done
                            if !accumulator.content().is_empty()
                                || (!workbench && saw_tool_calls) =>
                        {
                            accumulator.observe_usage(final_usage.as_ref());
                            let finished = run.take().expect("active local stream");
                            let (trace, stored) = finished.finish(
                                accumulator.content().to_owned(), accumulator.reasoning().to_owned(),
                                accumulator.usage(),
                                complete_json && saw_model && stopped && !saw_tool_calls,
                                false,
                            ).await;
                            if let Some(mut diagnostics) = diagnostics {
                                update_diagnostics(&mut diagnostics, trace, stored);
                                yield Ok(Bytes::from(encode_stream_event(&accumulator.done(diagnostics))));
                                return;
                            }
                            pending.clear();
                            break 'parse;
                        }
                        UpstreamDelta::Done | UpstreamDelta::Error { .. } | UpstreamDelta::ToolCalls(_)
                        | UpstreamDelta::Model(_) => {
                            if workbench {
                                break 'stream;
                            }
                            if let Some(failed) = run.take() {
                                failed.trace.record(Value::Null, false, "Invalid local completion".into()).await;
                            }
                            pending.clear();
                            break 'parse;
                        }
                    }
                }
            }
            if !workbench {
                yield Ok(chunk);
            }
        }
        if let Some(failed) = run {
            failed.trace.record(Value::Null, false, "Incomplete local stream".into()).await;
        }
        if workbench {
            let error = malformed_response();
            yield Ok(Bytes::from(encode_stream_event(&ChatEvent::Error {
                error: error.message.to_string(),
                code: error.code.to_string(),
            })));
        }
    };
    if workbench {
        ndjson_response(Body::from_stream(stream))
    } else {
        sdk_stream_headers(sse_headers(Body::from_stream(stream)))
    }
}

fn sdk_stream_headers(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn ndjson_response(body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, STREAM_MEDIA_TYPE),
            (header::CACHE_CONTROL, "no-cache"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::{fit_context_window, loopback_origin};
    use serde_json::json;

    #[test]
    fn the_local_budget_drops_old_turns_and_keeps_all_system_messages() {
        let opening = json!({"role": "system", "content": "Preserve privacy."});
        let pinned = json!({"role": "system", "content": "Use the current task constraints."});
        let recent = json!({"role": "user", "content": "This is the current question."});
        let mut payload = json!({
            "max_tokens": 128,
            "messages": [
                opening,
                {"role": "user", "content": "old turn ".repeat(400)},
                {"role": "assistant", "content": "old answer"},
                pinned,
                recent,
            ],
        });
        assert_eq!(fit_context_window(&mut payload, Some(512)).ok(), Some(2));
        assert_eq!(payload["messages"], json!([opening, pinned, recent]));
        assert_eq!(payload["max_tokens"], 128);
    }

    #[test]
    fn an_oversized_current_turn_is_refused_whole() {
        let mut payload = json!({
            "max_tokens": 128,
            "messages": [
                {"role": "user", "content": "large input ".repeat(300)},
                {"role": "user", "content": ""},
            ],
        });
        let original = payload.clone();
        assert_eq!(
            fit_context_window(&mut payload, Some(512))
                .err()
                .map(|error| error.code),
            Some("context_length_exceeded")
        );
        assert_eq!(payload, original);
    }

    #[test]
    fn model_endpoint_must_be_a_loopback_origin() {
        assert_eq!(
            loopback_origin("http://localhost:8081/").unwrap().as_str(),
            "http://127.0.0.1:8081/"
        );
        assert!(loopback_origin("http://[::1]:8081").is_some());
        for invalid in [
            "http://0.0.0.0:8081",
            "http://192.0.2.2:8081",
            "http://localhost.example:8081",
            "https://localhost:8081",
            "http://local:secret@127.0.0.1:8081",
            "http://127.0.0.1:8081/path",
            "http://127.0.0.1:8081/?query=value",
            "http://127.0.0.1:8081/#fragment",
        ] {
            assert!(loopback_origin(invalid).is_none(), "{invalid}");
        }
    }
}

//! Chat with an explicitly configured native llama-server on this host.

use std::net::IpAddr;
use std::path::Path;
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
use futures_util::{Stream, StreamExt, TryStreamExt};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::chat_execution::{UpstreamTurn, turn_from_payload};
use crate::chat_stream::{UpstreamDelta, decode_event};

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
    token: Option<String>,
    client: Client,
    timeout: Duration,
}

impl LlamaServer {
    fn from_env() -> Option<Self> {
        if !crate::scheduler_routes::env_bool("EDGE_INFERENCE_ENABLED", false)
            || crate::edge_status_routes::configured_provider() != "llama_server"
        {
            return None;
        }

        let origin = loopback_origin(&std::env::var("EDGE_LLAMA_BASE_URL").ok()?)?;
        let model = std::env::var("EDGE_MODEL_NAME").ok()?.trim().to_string();
        let alias = model.strip_prefix(MODEL_PREFIX)?;
        if alias.is_empty()
            || alias.len() > 120
            || !alias
                .bytes()
                .all(|character| character.is_ascii_alphanumeric() || b"._-".contains(&character))
        {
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
        let client = Client::builder()
            .connect_timeout(HEALTH_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;
        Some(Self {
            origin,
            model,
            token,
            client,
            timeout: Duration::from_secs(seconds),
        })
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
        if turn.model != self.model || turn.content().is_empty() {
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

fn prepare_payload(body: &Value, model: &str) -> Result<Value, LocalError> {
    let messages = body["messages"]
        .as_array()
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| invalid_request("messages must be a non-empty array"))?;
    if ["functions", "function_call", "response_format"]
        .iter()
        .any(|key| body.get(*key).is_some_and(|value| !value.is_null()))
        || (!body["tool_choice"].is_null() && body["tool_choice"] != "none")
        || body["tools"]
            .as_array()
            .map_or(!body["tools"].is_null(), |tools| !tools.is_empty())
    {
        return Err(invalid_request("This local model accepts text completions"));
    }
    let messages = messages
        .iter()
        .map(|message| {
            let role = message["role"].as_str();
            let content = message["content"].as_str();
            match (role, content) {
                (Some(role @ ("system" | "user" | "assistant")), Some(content)) => {
                    Ok(json!({ "role": role, "content": content }))
                }
                _ => Err(invalid_request(
                    "Local messages must have a supported role and text content",
                )),
            }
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
        None => limit,
    };
    let mut payload = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
        "max_tokens": max_tokens
    });
    for (key, max) in [("temperature", 2.0), ("top_p", 1.0)] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            let number = value
                .as_f64()
                .filter(|value| (0.0..=max).contains(value))
                .ok_or_else(|| invalid_request("Invalid generation settings"))?;
            payload[key] = json!(number);
        }
    }
    Ok(payload)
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
    let server = LlamaServer::from_env()?;
    let ready = server.ready().await;
    Some((server.model, ready))
}

pub(crate) async fn available_model() -> Option<String> {
    let (model, ready) = model_health().await?;
    ready.then_some(model)
}

pub(crate) fn configured_model() -> Option<String> {
    LlamaServer::from_env().map(|server| server.model)
}

pub(crate) fn supports_request(body: &Value, model: &str) -> bool {
    prepare_payload(body, model).is_ok()
}

pub(crate) async fn chat_completion(body: &Value) -> Result<Response, (StatusCode, Json<Value>)> {
    async fn complete(body: &Value) -> Result<Response, LocalError> {
        let server = LlamaServer::from_env().ok_or_else(local_unavailable)?;
        server.check_model(body)?;
        let mut payload = prepare_payload(body, &server.model)?;
        crate::native_rag::attach_chat_context(
            &crate::data_routes::workspace_root(),
            body,
            &mut payload,
        )
        .await
        .map_err(retrieval_error)?;
        let response = server.open_chat(&payload).await?;
        if payload["stream"] == true {
            return Ok((
                [
                    (header::CONTENT_TYPE, "text/event-stream"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                Body::from_stream(bounded_body(response, COMPLETION_BYTES)),
            )
                .into_response());
        }
        let (body, _) = server.read_completion(response).await?;
        Ok(Json(body).into_response())
    }

    complete(body).await.map_err(LocalError::openai)
}

pub(crate) async fn workbench_chat(body: &Value, root: &Path) -> Response {
    async fn complete(body: &Value, root: &Path) -> Result<Response, LocalError> {
        let server = LlamaServer::from_env().ok_or_else(local_unavailable)?;
        if requests_local_model(body.get("model")) {
            server.check_model(body)?;
        }
        let mut payload = prepare_workbench_payload(body, &server.model)?;
        let mut diagnostics = json!({"provider": "llama_server"});
        if let Some(rag) = crate::native_rag::attach_chat_context(root, body, &mut payload)
            .await
            .map_err(retrieval_error)?
        {
            diagnostics["localRag"] = rag;
        }
        let response = server.open_chat(&payload).await?;
        if payload["stream"] == true {
            return Ok(workbench_stream(response, server.model, diagnostics));
        }
        let (_, turn) = server.read_completion(response).await?;
        Ok(Json(json!({
            "id": turn.id,
            "model": turn.model,
            "content": turn.content(),
            "reasoning": turn.reasoning_content(),
            "usage": turn.usage,
            "diagnostics": diagnostics,
        }))
        .into_response())
    }

    complete(body, root)
        .await
        .unwrap_or_else(LocalError::workbench)
}

fn prepare_workbench_payload(body: &Value, model: &str) -> Result<Value, LocalError> {
    let mut payload = prepare_payload(body, model)?;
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

fn workbench_stream(response: reqwest::Response, model: String, diagnostics: Value) -> Response {
    let stream = async_stream::stream! {
        let received = bounded_body(response, COMPLETION_BYTES);
        futures_util::pin_mut!(received);
        let mut pending = Vec::new();
        let mut event_name = String::new();
        let mut accumulator = ChatStreamAccumulator::new();
        accumulator.observe_model(Some(&json!(model)));
        'stream: while let Some(chunk) = received.next().await {
            let Ok(chunk) = chunk else { break };
            pending.extend_from_slice(&chunk);
            while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=newline).collect();
                let Ok(line) = std::str::from_utf8(&line) else { break 'stream };
                for delta in decode_event(line, &mut event_name) {
                    match delta {
                        UpstreamDelta::Content(text) => yield Ok::<_, std::io::Error>(
                            Bytes::from(encode_stream_event(&accumulator.content_delta(&text)))
                        ),
                        UpstreamDelta::Reasoning(text) => yield Ok(
                            Bytes::from(encode_stream_event(&accumulator.reasoning_delta(&text)))
                        ),
                        UpstreamDelta::ResponseId(id) => accumulator.observe_id(Some(&json!(id))),
                        UpstreamDelta::Model(name) if name != model => break 'stream,
                        UpstreamDelta::Model(_) => {}
                        UpstreamDelta::Usage(usage) => accumulator.observe_usage(Some(&usage)),
                        UpstreamDelta::FinishReason(reason) => {
                            accumulator.observe_finish_reason(Some(&json!(reason)));
                        }
                        UpstreamDelta::Done if !accumulator.content().is_empty() => {
                            yield Ok(Bytes::from(encode_stream_event(&accumulator.done(diagnostics))));
                            return;
                        }
                        UpstreamDelta::Done | UpstreamDelta::Error { .. } | UpstreamDelta::ToolCalls(_) => {
                            break 'stream;
                        }
                    }
                }
            }
        }
        let error = malformed_response();
        yield Ok(Bytes::from(encode_stream_event(&ChatEvent::Error {
            error: error.message.to_string(),
            code: error.code.to_string(),
        })));
    };
    (
        [
            (header::CONTENT_TYPE, STREAM_MEDIA_TYPE),
            (header::CACHE_CONTROL, "no-cache"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::loopback_origin;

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

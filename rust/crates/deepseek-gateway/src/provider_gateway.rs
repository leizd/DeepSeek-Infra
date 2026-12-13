//! Configured text inference backends behind the native OpenAI-compatible API.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Json,
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::chat_stream::StreamChunkEncoder;
use crate::chat_telemetry::{ChatTrace, completion_headers, scope_payload};
use crate::provider_protocol::{Finish, Protocol, StreamState, TextRequest, Usage};
use crate::scheduler_routes::{env_bool, env_int_clamped};

const BODY_LIMIT: usize = 8 * 1024 * 1024;
const EVENT_LIMIT: usize = 256 * 1024;
const MODEL_CATALOG_LIMIT: usize = 64;
const AUTO_MODEL: &str = "route/auto";
static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
static HEALTH: OnceLock<Mutex<HashMap<String, ProviderHealth>>> = OnceLock::new();

type RouteError = (StatusCode, Json<Value>);

struct ProviderModel {
    id: String,
    name: String,
    protocol: Protocol,
    origin: Url,
    api_key: Option<String>,
}

struct ProviderCache {
    root: PathBuf,
    payload: Value,
    prompt: Value,
    scope: Value,
    trace: ChatTrace,
}

impl ProviderCache {
    fn new(model: &ProviderModel, request: &TextRequest, raw: &Value, outgoing: &Value) -> Self {
        let scope = scope_payload(raw);
        let root = crate::data_routes::workspace_root();
        let routing_key = json!({
            "scope": scope,
            "model": model.id,
            "origin": model.origin.as_str(),
            "max_tokens": request.max_tokens,
            "generation": outgoing.get("generationConfig"),
            "temperature": outgoing.get("temperature"),
            "top_p": outgoing.get("top_p"),
        });
        let digest = crate::rag_action_routes::blake2b_hex(routing_key.to_string().as_bytes(), 16);
        Self {
            trace: ChatTrace::new(&root, &model.id, request.stream, "external_model_provider"),
            root,
            scope,
            payload: json!({
                "memoryScope": format!("provider:{digest}"),
                "semanticCacheEnabled": raw["semanticCacheEnabled"] != false,
            }),
            prompt: json!({"model": model.id, "messages": request.messages}),
        }
    }
}

#[derive(Default)]
struct ProviderHealth {
    generation: u64,
    consecutive_failures: i64,
    retry_after: Option<Instant>,
    probe_in_progress: bool,
    latency_ms: Option<f64>,
}

struct ProviderAttempt {
    model_id: String,
    generation: u64,
    probe: bool,
    settled: bool,
}

impl ProviderAttempt {
    fn begin(model_id: &str) -> Result<Self, RouteError> {
        let mut health = provider_health();
        let provider = health.entry(model_id.to_string()).or_default();
        let probe = provider.retry_after.is_some();
        if provider
            .retry_after
            .is_some_and(|until| until > Instant::now())
            || provider.probe_in_progress
        {
            return Err(unavailable(
                "PROVIDER_CIRCUIT_OPEN",
                "The requested provider is temporarily unavailable",
            ));
        }
        provider.probe_in_progress = probe;
        Ok(Self {
            model_id: model_id.to_string(),
            generation: provider.generation,
            probe,
            settled: false,
        })
    }

    fn settle(mut self, duration: Option<Duration>) {
        let mut health = provider_health();
        let provider = health.entry(self.model_id.clone()).or_default();
        self.settled = true;
        if self.generation != provider.generation {
            return;
        }
        if let Some(duration) = duration {
            let latency = duration.as_secs_f64() * 1_000.0;
            provider.latency_ms = Some(
                provider
                    .latency_ms
                    .map_or(latency, |previous| previous * 0.8 + latency * 0.2),
            );
            provider.consecutive_failures = 0;
            provider.retry_after = None;
            provider.probe_in_progress = false;
            if self.probe {
                provider.generation = provider.generation.wrapping_add(1);
            }
        } else {
            provider.consecutive_failures = provider.consecutive_failures.saturating_add(1);
            let threshold = env_int_clamped("DEEPSEEK_PROVIDER_CIRCUIT_FAILURES", 3, 1, 20);
            let cooldown = env_int_clamped("DEEPSEEK_PROVIDER_CIRCUIT_RESET_SECONDS", 60, 1, 3600);
            if self.probe || provider.consecutive_failures >= threshold {
                provider.retry_after = Some(Instant::now() + Duration::from_secs(cooldown as u64));
                provider.generation = provider.generation.wrapping_add(1);
            }
            provider.probe_in_progress = false;
        }
    }
}

impl Drop for ProviderAttempt {
    fn drop(&mut self) {
        if !self.settled && self.probe {
            if let Some(provider) = provider_health()
                .get_mut(&self.model_id)
                .filter(|provider| provider.generation == self.generation)
            {
                provider.probe_in_progress = false;
            }
        }
    }
}

fn provider_health() -> std::sync::MutexGuard<'static, HashMap<String, ProviderHealth>> {
    HEALTH
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn protocol_for(id: &str) -> Option<Protocol> {
    match id.split_once('/')?.0 {
        "openai" => Some(Protocol::Responses),
        "anthropic" => Some(Protocol::Messages),
        "gemini" => Some(Protocol::GenerateContent),
        "deepseek" | "vllm" | "ollama" => Some(Protocol::ChatCompletions),
        _ => None,
    }
}

// Wire format alone says nothing about where a request may be sent.
fn loopback_model(id: &str) -> bool {
    id.starts_with("ollama/") || id.starts_with("vllm/")
}

pub(crate) fn recognizes(id: Option<&Value>) -> bool {
    id.and_then(Value::as_str).is_some_and(|id| {
        if id.starts_with("ollama/") {
            return configured_ids().iter().any(|configured| configured == id);
        }
        id == AUTO_MODEL || protocol_for(id).is_some()
    })
}

fn configured_ids() -> Vec<String> {
    let raw = std::env::var("DEEPSEEK_PROVIDER_MODELS").unwrap_or_default();
    let mut ids = Vec::new();
    for candidate in raw.split(',').map(str::trim).take(MODEL_CATALOG_LIMIT) {
        if protocol_for(candidate).is_some() && !ids.iter().any(|id: &String| id == candidate) {
            ids.push(candidate.to_string());
        }
    }
    ids
}

pub(crate) fn model_ids() -> Vec<String> {
    let mut models: Vec<_> = configured_ids()
        .into_iter()
        .filter(|id| ProviderModel::for_id(id).is_ok())
        .collect();
    if auto_enabled() && (!models.is_empty() || crate::native_llama::configured_model().is_some()) {
        models.push(AUTO_MODEL.to_string());
    }
    models
}

fn auto_enabled() -> bool {
    env_bool("DEEPSEEK_PROVIDER_AUTO_ENABLED", false)
}

pub(crate) fn budget_settings() -> deepseek_policy::budget_manager::BudgetSettings {
    let mut settings = deepseek_policy::budget_manager::BudgetSettings::default();
    let mut prices: Vec<_> = configured_prices().into_iter().collect();
    prices.sort_by(|left, right| left.0.cmp(&right.0));
    settings.pricing.extend(prices);
    settings
}

fn configured_prices() -> HashMap<String, (f64, f64)> {
    let raw = std::env::var("DEEPSEEK_PROVIDER_PRICES").unwrap_or_default();
    let prices: Value = serde_json::from_str(&raw).unwrap_or_default();
    configured_ids()
        .into_iter()
        .filter_map(|id| {
            let price = if let Some(entry) = prices.get(&id) {
                let input = entry["input"]
                    .as_f64()
                    .filter(|price| price.is_finite() && *price >= 0.0)?;
                let output = entry["output"]
                    .as_f64()
                    .filter(|price| price.is_finite() && *price >= 0.0)?;
                (input, output)
            } else if loopback_model(&id) {
                (0.0, 0.0)
            } else {
                let name = id.strip_prefix("deepseek/")?;
                deepseek_policy::budget_manager::BudgetSettings::default()
                    .pricing
                    .into_iter()
                    .find(|(candidate, _)| candidate == name)?
                    .1
            };
            Some((id, price))
        })
        .collect()
}

impl ProviderModel {
    fn for_id(id: &str) -> Result<Self, RouteError> {
        let protocol = protocol_for(id).ok_or_else(unknown_model)?;
        let (_, name) = id.split_once('/').ok_or_else(unknown_model)?;
        if name.is_empty()
            || name.len() > 160
            || !name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || b"._-:".contains(&byte)
                    || (loopback_model(id) && byte == b'/')
            })
        {
            return Err(unknown_model());
        }
        if id.starts_with("deepseek/") {
            let upstream = crate::chat_execution::UpstreamConfig::from_env();
            let invalid = || unavailable("PROVIDER_ORIGIN_INVALID", "Invalid DeepSeek endpoint");
            let endpoint = upstream.validate_origin().map_err(|_| invalid())?;
            let mut base = endpoint.clone();
            base.set_path("/");
            if !matches!(
                endpoint.path(),
                "/chat/completions" | "/v1/chat/completions"
            ) || provider_origin(base.as_str(), Some("api.deepseek.com")).is_none()
            {
                return Err(invalid());
            }
            if upstream.api_key.is_empty() {
                return Err(unavailable(
                    "PROVIDER_KEY_REQUIRED",
                    "The DeepSeek credential is unavailable",
                ));
            }
            return Ok(Self {
                id: id.to_owned(),
                name: name.to_owned(),
                protocol,
                origin: endpoint,
                api_key: Some(upstream.api_key),
            });
        }
        let (origin_var, key_var, cloud_host) = match protocol {
            Protocol::Responses => (
                "DEEPSEEK_OPENAI_ORIGIN",
                "OPENAI_API_KEY",
                Some("api.openai.com"),
            ),
            Protocol::Messages => (
                "DEEPSEEK_ANTHROPIC_ORIGIN",
                "ANTHROPIC_API_KEY",
                Some("api.anthropic.com"),
            ),
            Protocol::GenerateContent => (
                "DEEPSEEK_GEMINI_ORIGIN",
                "GEMINI_API_KEY",
                Some("generativelanguage.googleapis.com"),
            ),
            Protocol::ChatCompletions if id.starts_with("ollama/") => {
                ("DEEPSEEK_OLLAMA_ORIGIN", "OLLAMA_API_KEY", None)
            }
            Protocol::ChatCompletions => ("DEEPSEEK_VLLM_ORIGIN", "VLLM_API_KEY", None),
        };
        let raw_origin = std::env::var(origin_var)
            .ok()
            .filter(|origin| !origin.trim().is_empty())
            .unwrap_or_else(|| {
                cloud_host.map_or_else(
                    || {
                        if id.starts_with("ollama/") {
                            "http://127.0.0.1:11434".to_string()
                        } else {
                            "http://127.0.0.1:8002".to_string()
                        }
                    },
                    |host| format!("https://{host}"),
                )
            });
        let origin = provider_origin(&raw_origin, cloud_host).ok_or_else(|| {
            unavailable(
                "PROVIDER_ORIGIN_INVALID",
                "The model provider origin is invalid",
            )
        })?;
        let api_key = std::env::var(key_var)
            .ok()
            .filter(|key| !key.trim().is_empty());
        if cloud_host.is_some() && api_key.is_none() {
            return Err(unavailable(
                "PROVIDER_KEY_REQUIRED",
                "The model provider credential is unavailable",
            ));
        }
        Ok(Self {
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            origin,
            api_key,
        })
    }

    fn endpoint(&self, stream: bool) -> Url {
        let mut url = self.origin.clone();
        match self.protocol {
            Protocol::Responses => url.set_path("/v1/responses"),
            Protocol::Messages => url.set_path("/v1/messages"),
            Protocol::ChatCompletions if self.id.starts_with("deepseek/") => {}
            Protocol::ChatCompletions => url.set_path("/v1/chat/completions"),
            Protocol::GenerateContent => {
                let method = if stream {
                    "streamGenerateContent"
                } else {
                    "generateContent"
                };
                url.set_path(&format!("/v1beta/models/{}:{method}", self.name));
                if stream {
                    url.set_query(Some("alt=sse"));
                }
            }
        }
        url
    }

    fn authenticate(&self, request: RequestBuilder) -> RequestBuilder {
        let Some(key) = &self.api_key else {
            return request;
        };
        match self.protocol {
            Protocol::Responses | Protocol::ChatCompletions => request.bearer_auth(key),
            Protocol::Messages => request
                .header("x-api-key", key.as_str())
                .header("anthropic-version", "2023-06-01"),
            Protocol::GenerateContent => request.header("x-goog-api-key", key.as_str()),
        }
    }
}

fn provider_origin(raw: &str, cloud_host: Option<&str>) -> Option<Url> {
    if let Some(local) = crate::native_llama::loopback_origin(raw.trim()) {
        return Some(local);
    }
    let url = Url::parse(raw.trim()).ok()?;
    let allowed_host = cloud_host?;
    (url.scheme() == "https"
        && url.host_str() == Some(allowed_host)
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(crate) async fn chat_completion(body: &Value) -> Result<Response, RouteError> {
    if body["model"] != AUTO_MODEL {
        return dispatch(body).await;
    }
    if !auto_enabled() {
        return Err(unknown_model());
    }
    let input = TextRequest::parse(body, output_limit()).map_err(invalid_request)?;
    let budget = requested_budget(body)?.unwrap_or(f64::INFINITY);
    let prefer_latency = match body["routingPriority"].as_str() {
        Some("latency") => true,
        Some("cost") | None => false,
        _ => return Err(invalid_request("routingPriority must be cost or latency")),
    };
    let mut routed = body.clone();
    // Preserve a project carried on the original user turn before normalizing its text.
    let project = crate::native_rag::chat_project(body);
    if !project.is_empty() {
        routed["projectId"] = json!(project);
    }
    routed["messages"] = json!(input.messages);
    if let Some(fields) = routed.as_object_mut() {
        fields.remove("context_summary");
        fields.remove("contextSummary");
    }
    let local_only = requires_local(body)?;
    let simple_limit = env_int_clamped("EDGE_SIMPLE_MAX_CHARS", 6000, 256, 120_000) as usize;
    let simple = crate::edge_action_routes::edge_simple_enough(&routed, simple_limit);
    let selected = select_provider(&input, local_only, simple, prefer_latency, budget);
    // A complex turn can still run offline when no priced, healthy cloud candidate fits.
    // Only select before dispatch. Never send the same request again after an upstream error.
    if local_only || simple || selected.is_err() {
        if let Some(model) = crate::native_llama::available_model()
            .await
            .filter(|model| crate::native_llama::supports_request(&routed, model))
        {
            routed["model"] = json!(model);
            return crate::native_llama::chat_completion(&routed).await;
        }
    }
    if body["localRagEnabled"] == true {
        return Err(unavailable(
            "LOCAL_MODEL_UNAVAILABLE",
            "Local retrieval requires an available llama-server model",
        ));
    }
    routed["model"] = json!(selected?);
    dispatch(&routed).await
}

fn select_provider(
    input: &TextRequest,
    local_only: bool,
    simple: bool,
    prefer_latency: bool,
    budget: f64,
) -> Result<String, RouteError> {
    let input_estimate = estimated_input_tokens(input);
    let health = provider_health();
    let now = Instant::now();
    let selected = configured_prices()
        .into_iter()
        .filter_map(|(id, (input_price, output_price))| {
            let protocol = protocol_for(&id)?;
            let local = loopback_model(&id);
            if (local_only && !local)
                || ProviderModel::for_id(&id).is_err()
                || (protocol == Protocol::Responses && input.max_tokens < 16)
            {
                return None;
            }
            let state = health.get(&id);
            if state.is_some_and(|state| {
                state.probe_in_progress || state.retry_after.is_some_and(|until| until > now)
            }) {
                return None;
            }
            let cost = estimated_cost(
                input_estimate,
                input.max_tokens,
                (input_price, output_price),
            );
            if cost > budget {
                return None;
            }
            let latency = state.and_then(|state| state.latency_ms).unwrap_or(3_500.0);
            let fit = u8::from(simple != local);
            let (first, second) = if prefer_latency {
                (latency, cost)
            } else {
                (cost, latency)
            };
            Some((id, fit, first, second))
        })
        .min_by(|a, b| {
            a.1.cmp(&b.1)
                .then(a.2.total_cmp(&b.2))
                .then(a.3.total_cmp(&b.3))
                .then(a.0.cmp(&b.0))
        });
    selected.map(|(id, _, _, _)| id).ok_or_else(|| {
        unavailable(
            "NO_ELIGIBLE_MODEL",
            "No configured model satisfies this routing request",
        )
    })
}

fn output_limit() -> u64 {
    env_int_clamped("DEEPSEEK_PROVIDER_MAX_TOKENS", 4_096, 16, 65_536) as u64
}

pub(crate) fn requested_budget(body: &Value) -> Result<Option<f64>, RouteError> {
    body.get("maxEstimatedCostUsd")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or_else(|| invalid_request("maxEstimatedCostUsd must be a nonnegative number"))
        })
        .transpose()
}

fn estimated_input_tokens(input: &TextRequest) -> f64 {
    json!(input.messages).to_string().len().saturating_add(64) as f64
}

fn estimated_cost(input: f64, output: u64, (input_price, output_price): (f64, f64)) -> f64 {
    (input * input_price + output as f64 * output_price) / 1_000_000.0
}

/// Estimate the initial exchange from the fully assembled prompt, including tools.
/// This is an admission estimate. The ledger uses observed usage across all rounds.
pub(crate) fn check_deepseek_budget(
    limit: f64,
    model: &str,
    body: &Value,
) -> Result<(), RouteError> {
    let settings = budget_settings();
    let price = settings
        .pricing
        .into_iter()
        .find(|(id, _)| id == model)
        .ok_or_else(|| {
            unavailable(
                "PROVIDER_PRICE_REQUIRED",
                "Configure provider pricing to apply a budget",
            )
        })?
        .1;
    let input = body.to_string().len().saturating_add(64) as f64;
    let output = body["max_tokens"].as_u64().unwrap_or_else(output_limit);
    check_cost(estimated_cost(input, output, price), limit)
}

fn check_cost(cost: f64, limit: f64) -> Result<(), RouteError> {
    if cost > limit {
        return Err(error(
            StatusCode::PAYMENT_REQUIRED,
            "PROVIDER_BUDGET_EXCEEDED",
            "The estimated request cost exceeds the requested budget",
        ));
    }
    Ok(())
}

async fn dispatch(body: &Value) -> Result<Response, RouteError> {
    let model_id = body["model"].as_str().ok_or_else(unknown_model)?;
    if !configured_ids().iter().any(|id| id == model_id) {
        return Err(unknown_model());
    }
    let model = ProviderModel::for_id(model_id)?;
    if body["localRagEnabled"] == true {
        return Err(invalid_request(
            "Select a llama-server model for local retrieval",
        ));
    }
    if requires_local(body)? && !loopback_model(&model.id) {
        return Err(privacy_required());
    }
    let input = TextRequest::parse(body, output_limit()).map_err(invalid_request)?;
    let budget = requested_budget(body)?;
    if model.protocol == Protocol::Responses && input.max_tokens < 16 {
        return Err(invalid_request(
            "Responses models require at least 16 output tokens",
        ));
    }
    let created = crate::now_unix_seconds();
    let mut outgoing = model.protocol.body(&model.name, &input);
    if model.id.starts_with("deepseek/") {
        outgoing["thinking"] = json!({"type": "disabled"});
    }
    let cache = ProviderCache::new(&model, &input, body, &outgoing);
    let lookup =
        crate::semantic_cache::lookup_turn(&cache.root, &cache.payload, &cache.prompt).await;
    let cache_miss = lookup
        .as_ref()
        .filter(|result| result.diagnostics["checked"] == true)
        .map(|_| false);
    if let Some(hit) = lookup.and_then(|result| result.hit) {
        let trace =
            record_provider_completion(cache, &model.id, Usage::default(), None, true).await;
        let response = if input.stream {
            crate::chat_stream::cached_stream_response(&hit, created, input.include_usage)
        } else {
            completion_response(
                hit.id,
                &hit.model,
                hit.content,
                Finish::Stop,
                Usage::default(),
                created,
            )
        };
        return Ok(completion_headers(response, trace, Some(true), 0));
    }
    if let Some(limit) = budget {
        let price = configured_prices().get(&model.id).copied().ok_or_else(|| {
            unavailable(
                "PROVIDER_PRICE_REQUIRED",
                "Configure provider pricing to apply a budget",
            )
        })?;
        check_cost(
            estimated_cost(estimated_input_tokens(&input), input.max_tokens, price),
            limit,
        )?;
    }
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
        })
        .as_ref()
        .map_err(|_| provider_failure())?;
    let attempt = ProviderAttempt::begin(&model.id)?;
    let started = Instant::now();
    let timeout = env_int_clamped("DEEPSEEK_PROVIDER_TIMEOUT_SECONDS", 120, 5, 600);
    let request = client
        .post(model.endpoint(input.stream))
        .timeout(Duration::from_secs(timeout as u64))
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::ACCEPT,
            if input.stream {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .body(outgoing.to_string());
    let response = match model.authenticate(request).send().await {
        Ok(response) => response,
        Err(_) => {
            attempt.settle(None);
            return Err(provider_failure());
        }
    };
    if !response.status().is_success() {
        if response.status().is_server_error() || response.status() == StatusCode::TOO_MANY_REQUESTS
        {
            attempt.settle(None);
        }
        return Err(error(
            StatusCode::BAD_GATEWAY,
            "PROVIDER_REQUEST_REJECTED",
            "The provider rejected the request",
        ));
    }
    let completion_id = completion_id(created);
    if input.stream {
        let event_stream = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        if !event_stream {
            attempt.settle(None);
            return Err(provider_failure());
        }
        let trace = cache.trace.id();
        let stream = stream_response(
            response,
            model,
            input,
            attempt,
            completion_id,
            created,
            started,
            cache,
        );
        return Ok(completion_headers(stream, trace, cache_miss, 0));
    }
    let completion = async {
        let document = crate::native_llama::read_json(response, BODY_LIMIT).await?;
        model.protocol.completion(&document).ok()
    }
    .await;
    let Some((content, finish, usage)) = completion else {
        attempt.settle(None);
        return Err(provider_failure());
    };
    attempt.settle(Some(started.elapsed()));
    let trace = record_provider_completion(
        cache,
        &model.id,
        usage,
        (finish == Finish::Stop).then(|| content.clone()),
        false,
    )
    .await;
    let response = completion_response(completion_id, &model.id, content, finish, usage, created);
    Ok(completion_headers(response, trace, cache_miss, 0))
}

fn completion_response(
    id: String,
    model: &str,
    content: String,
    finish: Finish,
    usage: Usage,
    created: i64,
) -> Response {
    Json(json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": finish.as_str()}],
        "usage": usage.wire(),
    })).into_response()
}

#[allow(clippy::too_many_arguments)]
fn stream_response(
    response: reqwest::Response,
    model: ProviderModel,
    input: TextRequest,
    attempt: ProviderAttempt,
    id: String,
    created: i64,
    started: Instant,
    cache: ProviderCache,
) -> Response {
    let encoder = StreamChunkEncoder::new(id, created, model.id.clone());
    let body = async_stream::stream! {
        let bytes = crate::native_llama::bounded_body(response, BODY_LIMIT);
        futures_util::pin_mut!(bytes);
        let mut decoder = StreamState::default();
        let mut pending = Vec::new();
        let mut data = String::new();
        let mut content = String::new();
        let mut bad_stream = false;
        yield Ok::<Bytes, std::io::Error>(Bytes::from(encoder.role_frame()));
        'read: while let Some(chunk) = bytes.next().await {
            let Ok(chunk) = chunk else {
                bad_stream = true;
                break;
            };
            pending.extend_from_slice(&chunk);
            let mut lines = pending.split_inclusive(|byte| *byte == b'\n');
            let mut consumed = 0;
            for line in lines.by_ref().take_while(|line| line.ends_with(b"\n")) {
                consumed += line.len();
                let Ok(line) = std::str::from_utf8(line) else {
                    bad_stream = true;
                    break 'read;
                };
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(content) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(content.strip_prefix(' ').unwrap_or(content));
                    if data.len() > EVENT_LIMIT {
                        bad_stream = true;
                        break 'read;
                    }
                } else if line.is_empty() && !data.is_empty() {
                    match decoder.apply(model.protocol, &data) {
                        Ok(Some(text)) if !text.is_empty() => {
                            content.push_str(&text);
                            yield Ok(Bytes::from(encoder.content_frame(&text)));
                        }
                        Ok(_) => {}
                        Err(_) => {
                            bad_stream = true;
                            break 'read;
                        }
                    }
                    if decoder.complete {
                        break 'read;
                    }
                    data.clear();
                }
            }
            pending.drain(..consumed);
            if pending.len().saturating_add(data.len()) > EVENT_LIMIT {
                bad_stream = true;
                break;
            }
        }
        let completed = !bad_stream && !content.is_empty()
            && (decoder.complete || (model.protocol == Protocol::GenerateContent
                && decoder.finish.is_some() && pending.is_empty() && data.is_empty()));
        attempt.settle(completed.then(|| started.elapsed()));
        if completed {
            let finish = decoder.finish.unwrap_or(Finish::Stop);
            record_provider_completion(cache, &model.id, decoder.usage,
                (finish == Finish::Stop).then_some(content), false).await;
            yield Ok(Bytes::from(encoder.chunk(json!({}), Some(finish.as_str()))));
            if input.include_usage {
                yield Ok(Bytes::from(encoder.usage_frame(&decoder.usage.wire())));
            }
        } else {
            let error = "The model provider stream ended without a completion";
            cache.trace.record(Value::Null, false, error.into()).await;
            yield Ok(Bytes::from(StreamChunkEncoder::error_frame(error)));
        }
        yield Ok(Bytes::from(encoder.done_frame()));
    };
    crate::chat_stream::sse_headers(Body::from_stream(body))
}

async fn record_provider_completion(
    cache: ProviderCache,
    model: &str,
    usage: Usage,
    cacheable_content: Option<String>,
    cache_hit: bool,
) -> Option<String> {
    let model = model.to_string();
    let usage = usage.wire();
    tokio::task::spawn_blocking(move || {
        if !cache_hit {
            if let Ok(assembly) = crate::assembly_env::NativeAssembly::from_env() {
                crate::chat_ndjson::record_turn_spend(
                    &assembly,
                    &cache.scope,
                    &model,
                    &usage,
                    0,
                    0,
                );
            }
            if let Some(content) = cacheable_content {
                crate::semantic_cache::store(
                    &cache.root,
                    &cache.payload,
                    &cache.prompt,
                    &model,
                    &content,
                    "",
                    &usage,
                    false,
                );
            }
        }
        cache.trace.finish(&json!({"usage": usage}), cache_hit, "")
    })
    .await
    .ok()
    .flatten()
}

fn completion_id(created: i64) -> String {
    use deepseek_policy::entropy::{Entropy, SystemEntropy};
    let suffix = SystemEntropy
        .new_file_id()
        .unwrap_or_else(|_| created.to_string());
    format!("chatcmpl-{suffix}")
}

fn error(status: StatusCode, code: &'static str, message: &'static str) -> RouteError {
    let kind = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "upstream_error"
    };
    (
        status,
        Json(json!({"error": {"type": kind, "code": code, "message": message}})),
    )
}

pub(crate) fn privacy_required() -> RouteError {
    error(
        StatusCode::FORBIDDEN,
        "PRIVACY_REQUIRES_LOCAL_MODEL",
        "Select a local model for this request",
    )
}

pub(crate) fn requires_local(body: &Value) -> Result<bool, RouteError> {
    if !body["localRagEnabled"].is_null() && !body["localRagEnabled"].is_boolean() {
        return Err(invalid_request("localRagEnabled must be a boolean"));
    }
    match body.get("privacy").filter(|value| !value.is_null()) {
        None => Ok(body["localRagEnabled"] == true),
        Some(value) if value == "cloud_allowed" => Ok(body["localRagEnabled"] == true),
        Some(value) if value == "local_only" => Ok(true),
        _ => Err(invalid_request(
            "privacy must be local_only or cloud_allowed",
        )),
    }
}

fn unavailable(code: &'static str, message: &'static str) -> RouteError {
    error(StatusCode::SERVICE_UNAVAILABLE, code, message)
}

fn unknown_model() -> RouteError {
    error(
        StatusCode::NOT_FOUND,
        "model_not_found",
        "The requested provider model is not configured",
    )
}

fn invalid_request(message: &'static str) -> RouteError {
    error(StatusCode::BAD_REQUEST, "invalid_payload", message)
}

fn provider_failure() -> RouteError {
    error(
        StatusCode::BAD_GATEWAY,
        "PROVIDER_UNAVAILABLE",
        "The model provider did not return a valid response",
    )
}

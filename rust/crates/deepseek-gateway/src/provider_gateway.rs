//! Configured multi-model inference backends behind the native OpenAI-compatible
//! APIs (`/v1/chat/completions`, `/v1/responses`) and Workbench (`/api/chat`).
//!
//! Supports OpenAI Responses, Anthropic Messages, Gemini GenerateContent, DeepSeek,
//! vLLM, and Ollama with multimodal inputs, tool calling, structured outputs,
//! semantic caching, budget accounting, trace propagation, circuit breaking,
//! optional custom HTTPS origins, and ordered pre-stream failover.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Json,
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use deepseek_policy::chat_stream_events::{
    ChatEvent, ChatStreamAccumulator, STREAM_MEDIA_TYPE, encode_stream_event,
};
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::chat_stream::StreamChunkEncoder;
use crate::chat_telemetry::{ChatTrace, completion_headers, provider_headers, scope_payload};
use crate::provider_protocol::{
    Finish, Protocol, ProviderCompletion, ProviderRequest, StreamDelta, StreamState, Usage,
};
use crate::scheduler_routes::{env_bool, env_int_clamped};

const BODY_LIMIT: usize = 8 * 1024 * 1024;
const EVENT_LIMIT: usize = 256 * 1024;
const MODEL_CATALOG_LIMIT: usize = 64;
const MAX_FALLBACK_CANDIDATES: usize = 8;
pub(crate) const AUTO_MODEL: &str = "route/auto";
static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
static HEALTH: OnceLock<Mutex<HashMap<String, ProviderHealth>>> = OnceLock::new();

pub(crate) type RouteError = (StatusCode, Json<Value>);

pub(crate) struct ProviderModel {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) protocol: Protocol,
    origin: Url,
    api_key: Option<String>,
}

pub(crate) struct ProviderCache {
    root: PathBuf,
    payload: Value,
    prompt: Value,
    scope: Value,
    pub(crate) trace: ChatTrace,
    pub(crate) eligible: bool,
}

impl ProviderCache {
    fn new(
        model: &ProviderModel,
        request: &ProviderRequest,
        raw: &Value,
        outgoing: &Value,
    ) -> Self {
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
        let eligible = request.cacheable();
        Self {
            trace: ChatTrace::new(&root, &model.id, request.stream, "external_model_provider"),
            root,
            scope,
            payload: json!({
                "memoryScope": format!("provider:{digest}"),
                "semanticCacheEnabled": eligible && raw["semanticCacheEnabled"] != false,
            }),
            prompt: json!({"model": model.id, "messages": request.messages}),
            eligible,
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

pub(crate) struct ProviderAttempt {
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

    pub(crate) fn settle(mut self, duration: Option<Duration>) {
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

fn protocol_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Responses => "openai_responses",
        Protocol::Messages => "anthropic_messages",
        Protocol::GenerateContent => "gemini_generate_content",
        Protocol::ChatCompletions => "chat_completions",
    }
}

// Wire format alone says nothing about where a request may be sent.
pub(crate) fn loopback_model(id: &str) -> bool {
    id.starts_with("ollama/") || id.starts_with("vllm/") || id.starts_with("llama/")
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

pub(crate) fn auto_enabled() -> bool {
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

fn allowed_custom_hosts() -> Vec<String> {
    std::env::var("DEEPSEEK_PROVIDER_ALLOWED_HOSTS")
        .unwrap_or_default()
        .split(',')
        .map(|entry| entry.trim().to_ascii_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn is_disallowed_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_loopback()
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn custom_origin_allowed(host: &str) -> bool {
    let normalized = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        if is_disallowed_private_ip(ip) {
            return false;
        }
    }
    if env_bool("DEEPSEEK_PROVIDER_ALLOW_CUSTOM_ORIGINS", false) {
        return true;
    }
    allowed_custom_hosts()
        .iter()
        .any(|allowed| allowed == &normalized)
}

fn join_origin_path(base: &Url, suffix: &str) -> Url {
    let mut url = base.clone();
    let prefix = base.path().trim_end_matches('/');
    if prefix.is_empty() {
        url.set_path(suffix);
    } else {
        url.set_path(&format!("{prefix}{suffix}"));
    }
    url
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
        match self.protocol {
            Protocol::Responses => join_origin_path(&self.origin, "/v1/responses"),
            Protocol::Messages => join_origin_path(&self.origin, "/v1/messages"),
            Protocol::ChatCompletions if self.id.starts_with("deepseek/") => self.origin.clone(),
            Protocol::ChatCompletions => join_origin_path(&self.origin, "/v1/chat/completions"),
            Protocol::GenerateContent => {
                let method = if stream {
                    "streamGenerateContent"
                } else {
                    "generateContent"
                };
                let mut url = join_origin_path(
                    &self.origin,
                    &format!("/v1beta/models/{}:{method}", self.name),
                );
                if stream {
                    url.set_query(Some("alt=sse"));
                }
                url
            }
        }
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
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    if cloud_host == Some(host) && url.port_or_known_default() == Some(443) && url.path() == "/" {
        return Some(url);
    }
    if custom_origin_allowed(host)
        && !url
            .path_segments()
            .is_some_and(|mut segments| segments.any(|segment| segment == ".."))
    {
        return Some(url);
    }
    None
}

fn explicit_fallbacks(body: &Value) -> Result<Vec<String>, RouteError> {
    let mut list = Vec::new();
    if let Some(raw) = body.get("fallbackModels").filter(|v| !v.is_null()) {
        let items = raw
            .as_array()
            .ok_or_else(|| invalid_request("fallbackModels must be an array of model IDs"))?;
        for item in items.iter().take(MAX_FALLBACK_CANDIDATES) {
            let id = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_request("fallbackModels entries must be model IDs"))?;
            if !list.iter().any(|existing| existing == id) {
                list.push(id.to_string());
            }
        }
        return Ok(list);
    }
    if let Ok(raw) = std::env::var("DEEPSEEK_PROVIDER_FALLBACK_MODELS") {
        for item in raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(MAX_FALLBACK_CANDIDATES)
        {
            if !list.iter().any(|existing| existing == item) {
                list.push(item.to_string());
            }
        }
    }
    Ok(list)
}

fn is_retryable_failover(err: &RouteError) -> bool {
    matches!(
        err.1.0["error"]["code"].as_str(),
        Some(
            "PROVIDER_CIRCUIT_OPEN"
                | "PROVIDER_UNAVAILABLE"
                | "PROVIDER_REQUEST_REJECTED"
                | "LOCAL_MODEL_UNAVAILABLE"
        )
    )
}

fn parse_routing_priority(body: &Value) -> Result<bool, RouteError> {
    match body["routingPriority"].as_str() {
        Some("latency") => Ok(true),
        Some("cost") | None => Ok(false),
        _ => Err(invalid_request("routingPriority must be cost or latency")),
    }
}

async fn resolve_auto_candidates(body: &Value) -> Result<(Value, Vec<String>), RouteError> {
    if !auto_enabled() {
        return Err(unknown_model());
    }
    let input = ProviderRequest::parse(body, output_limit()).map_err(invalid_request)?;
    let budget = requested_budget(body)?.unwrap_or(f64::INFINITY);
    let prefer_latency = parse_routing_priority(body)?;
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
    let ranked = rank_providers(&input, local_only, simple, prefer_latency, budget);
    let local_models = crate::native_llama::available_models().await;
    let eligible_local: Vec<String> = local_models
        .into_iter()
        .filter(|model| crate::native_llama::supports_request(&routed, model))
        .collect();
    if body["localRagEnabled"] == true {
        if eligible_local.is_empty() {
            return Err(unavailable(
                "LOCAL_MODEL_UNAVAILABLE",
                "Local retrieval requires an available llama-server model",
            ));
        }
        return Ok((routed, eligible_local));
    }
    let mut candidates = Vec::new();
    let push_unique = |target: &mut Vec<String>, id: String| {
        if !target.iter().any(|existing| existing == &id) {
            target.push(id);
        }
    };
    if local_only || simple {
        for model in &eligible_local {
            push_unique(&mut candidates, model.clone());
        }
    }
    for model in ranked {
        push_unique(&mut candidates, model);
    }
    if !(local_only || simple) {
        // Offline / failover safety net for complex turns when cloud candidates are unavailable.
        for model in eligible_local {
            push_unique(&mut candidates, model);
        }
    }
    if candidates.is_empty() {
        return Err(unavailable(
            "NO_ELIGIBLE_MODEL",
            "No configured model satisfies this routing request",
        ));
    }
    Ok((routed, candidates))
}

pub(crate) async fn chat_completion(body: &Value) -> Result<Response, RouteError> {
    if body["model"] == AUTO_MODEL {
        let (mut routed, candidates) = resolve_auto_candidates(body).await?;
        let mut last_error = None;
        for (attempt_idx, candidate) in candidates.into_iter().enumerate() {
            routed["model"] = json!(candidate);
            let outcome = if candidate.starts_with("llama/") {
                crate::native_llama::chat_completion(&routed)
                    .await
                    .map(|response| provider_headers(response, &candidate, attempt_idx))
            } else {
                dispatch_single(&routed, attempt_idx).await
            };
            match outcome {
                Ok(response) => return Ok(response),
                Err(err) if is_retryable_failover(&err) => {
                    last_error = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        return Err(last_error.unwrap_or_else(|| {
            unavailable(
                "NO_ELIGIBLE_MODEL",
                "No configured model satisfies this routing request",
            )
        }));
    }

    let primary = body["model"]
        .as_str()
        .ok_or_else(unknown_model)?
        .to_string();
    let fallbacks = explicit_fallbacks(body)?;
    if fallbacks.is_empty() {
        return dispatch_single(body, 0).await;
    }
    let mut candidates = vec![primary];
    for fallback in fallbacks {
        if !candidates.iter().any(|existing| existing == &fallback) {
            candidates.push(fallback);
        }
    }
    let mut routed = body.clone();
    let mut last_error = None;
    for (attempt_idx, candidate) in candidates.into_iter().enumerate() {
        routed["model"] = json!(candidate);
        let outcome = if candidate.starts_with("llama/") {
            crate::native_llama::chat_completion(&routed)
                .await
                .map(|response| provider_headers(response, &candidate, attempt_idx))
        } else {
            dispatch_single(&routed, attempt_idx).await
        };
        match outcome {
            Ok(response) => return Ok(response),
            Err(err) if is_retryable_failover(&err) => {
                last_error = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_error.unwrap_or_else(provider_failure))
}

fn rank_providers(
    input: &ProviderRequest,
    local_only: bool,
    simple: bool,
    prefer_latency: bool,
    budget: f64,
) -> Vec<String> {
    let input_estimate = estimated_input_tokens(input);
    let health = provider_health();
    let now = Instant::now();
    let mut candidates: Vec<(String, u8, f64, f64)> = configured_prices()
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
        .collect();
    candidates.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then(a.2.total_cmp(&b.2))
            .then(a.3.total_cmp(&b.3))
            .then(a.0.cmp(&b.0))
    });
    candidates.into_iter().map(|(id, _, _, _)| id).collect()
}

pub(crate) fn preview_candidates(
    body: &Value,
    local_only: bool,
    simple: bool,
    prefer_latency: bool,
    budget: f64,
) -> Value {
    let input = ProviderRequest::parse(body, output_limit()).ok();
    let input_estimate = input.as_ref().map_or(256.0, estimated_input_tokens);
    let max_tokens = input
        .as_ref()
        .map_or_else(output_limit, |req| req.max_tokens);
    let prices = configured_prices();
    let ranked = input
        .as_ref()
        .map(|req| rank_providers(req, local_only, simple, prefer_latency, budget))
        .unwrap_or_default();
    let health = provider_health();
    let now = Instant::now();
    let entries: Vec<Value> = configured_ids()
        .into_iter()
        .map(|id| {
            let local = loopback_model(&id);
            let ready = ProviderModel::for_id(&id).is_ok();
            let state = health.get(&id);
            let circuit_open = state.is_some_and(|s| {
                s.probe_in_progress || s.retry_after.is_some_and(|until| until > now)
            });
            let est_cost = prices
                .get(&id)
                .map(|price| estimated_cost(input_estimate, max_tokens, *price));
            let eligible = ranked.iter().any(|candidate| candidate == &id);
            json!({
                "id": id,
                "local": local,
                "configured": ready,
                "circuitOpen": circuit_open,
                "latencyMs": state.and_then(|s| s.latency_ms),
                "estimatedCostUsd": est_cost,
                "eligible": eligible,
            })
        })
        .collect();
    json!({
        "autoEnabled": auto_enabled(),
        "selected": ranked.first(),
        "ranked": ranked,
        "candidates": entries,
    })
}

pub(crate) fn status_snapshot() -> Value {
    let prices = configured_prices();
    let health = provider_health();
    let now = Instant::now();
    let models: Vec<Value> = configured_ids()
        .into_iter()
        .map(|id| {
            let protocol = protocol_for(&id).map_or("unknown", protocol_label);
            let model_result = ProviderModel::for_id(&id);
            let ready = model_result.is_ok();
            let error_code = model_result
                .err()
                .and_then(|(_, body)| body.0["error"]["code"].as_str().map(str::to_owned));
            let state = health.get(&id);
            let (circuit_state, retry_after_secs) = match state {
                Some(s) if s.probe_in_progress => ("half_open", 0_u64),
                Some(s) if s.retry_after.is_some_and(|until| until > now) => (
                    "open",
                    s.retry_after
                        .unwrap()
                        .saturating_duration_since(now)
                        .as_secs(),
                ),
                _ => ("closed", 0_u64),
            };
            let pricing = prices
                .get(&id)
                .map(|(input, output)| json!({"inputPer1M": input, "outputPer1M": output}));
            json!({
                "id": id,
                "protocol": protocol,
                "local": loopback_model(&id),
                "ready": ready,
                "errorCode": error_code,
                "circuit": circuit_state,
                "consecutiveFailures": state.map_or(0, |s| s.consecutive_failures),
                "retryAfterSeconds": retry_after_secs,
                "latencyMs": state.and_then(|s| s.latency_ms),
                "pricing": pricing,
            })
        })
        .collect();
    json!({
        "autoEnabled": auto_enabled(),
        "customOriginsAllowed": env_bool("DEEPSEEK_PROVIDER_ALLOW_CUSTOM_ORIGINS", false),
        "allowedCustomHosts": allowed_custom_hosts(),
        "models": models,
    })
}

pub(crate) fn output_limit() -> u64 {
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

fn estimated_input_tokens(input: &ProviderRequest) -> f64 {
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

pub(crate) struct ProviderStream {
    pub(crate) model: ProviderModel,
    pub(crate) input: ProviderRequest,
    pub(crate) response: reqwest::Response,
    pub(crate) attempt: ProviderAttempt,
    pub(crate) started: Instant,
    pub(crate) cache: ProviderCache,
    pub(crate) cache_miss: Option<bool>,
    pub(crate) failover_count: usize,
}

pub(crate) enum ProviderDispatch {
    CacheHit {
        model_id: String,
        hit: crate::semantic_cache::CacheHit,
        trace: Option<String>,
        failover_count: usize,
    },
    Completed {
        model_id: String,
        completion: ProviderCompletion,
        trace: Option<String>,
        cache_miss: Option<bool>,
        failover_count: usize,
    },
    Streaming(Box<ProviderStream>),
}

pub(crate) async fn execute_provider(
    body: &Value,
    failover_count: usize,
) -> Result<ProviderDispatch, RouteError> {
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
    let input = ProviderRequest::parse(body, output_limit()).map_err(invalid_request)?;
    let budget = requested_budget(body)?;
    if model.protocol == Protocol::Responses && input.max_tokens < 16 {
        return Err(invalid_request(
            "Responses models require at least 16 output tokens",
        ));
    }
    let mut outgoing = model.protocol.body(&model.name, &input);
    if model.id.starts_with("deepseek/") {
        outgoing["thinking"] = json!({"type": "disabled"});
    }
    let cache = ProviderCache::new(&model, &input, body, &outgoing);
    let lookup = if cache.eligible {
        crate::semantic_cache::lookup_turn(&cache.root, &cache.payload, &cache.prompt).await
    } else {
        None
    };
    let cache_miss = lookup
        .as_ref()
        .filter(|result| result.diagnostics["checked"] == true)
        .map(|_| false);
    if let Some(hit) = lookup.and_then(|result| result.hit) {
        let trace =
            record_provider_completion(cache, &model.id, Usage::default(), None, true).await;
        return Ok(ProviderDispatch::CacheHit {
            model_id: model.id,
            hit,
            trace,
            failover_count,
        });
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
        return Ok(ProviderDispatch::Streaming(Box::new(ProviderStream {
            model,
            input,
            response,
            attempt,
            started,
            cache,
            cache_miss,
            failover_count,
        })));
    }
    let completion = async {
        let document = crate::native_llama::read_json(response, BODY_LIMIT).await?;
        model.protocol.completion(&document).ok()
    }
    .await;
    let Some(completion) = completion else {
        attempt.settle(None);
        return Err(provider_failure());
    };
    attempt.settle(Some(started.elapsed()));
    let cacheable_content = (cache.eligible
        && completion.finish == Finish::Stop
        && completion.tool_calls.is_empty()
        && !completion.content.is_empty())
    .then(|| completion.content.clone());
    let trace =
        record_provider_completion(cache, &model.id, completion.usage, cacheable_content, false)
            .await;
    Ok(ProviderDispatch::Completed {
        model_id: model.id,
        completion,
        trace,
        cache_miss,
        failover_count,
    })
}

pub(crate) async fn execute_with_auto_or_failover(
    body: &Value,
) -> Result<ProviderDispatch, RouteError> {
    if body["model"] == AUTO_MODEL {
        let (mut routed, candidates) = resolve_auto_candidates(body).await?;
        let mut last_error = None;
        for (attempt_idx, candidate) in candidates.into_iter().enumerate() {
            if candidate.starts_with("llama/") {
                continue;
            }
            routed["model"] = json!(candidate);
            match execute_provider(&routed, attempt_idx).await {
                Ok(dispatch) => return Ok(dispatch),
                Err(err) if is_retryable_failover(&err) => last_error = Some(err),
                Err(err) => return Err(err),
            }
        }
        return Err(last_error.unwrap_or_else(|| {
            unavailable(
                "NO_ELIGIBLE_MODEL",
                "No configured model satisfies this routing request",
            )
        }));
    }
    let primary = body["model"]
        .as_str()
        .ok_or_else(unknown_model)?
        .to_string();
    let fallbacks = explicit_fallbacks(body)?;
    if fallbacks.is_empty() {
        return execute_provider(body, 0).await;
    }
    let mut candidates = vec![primary];
    for fallback in fallbacks {
        if !candidates.iter().any(|existing| existing == &fallback)
            && !fallback.starts_with("llama/")
        {
            candidates.push(fallback);
        }
    }
    let mut routed = body.clone();
    let mut last_error = None;
    for (attempt_idx, candidate) in candidates.into_iter().enumerate() {
        routed["model"] = json!(candidate);
        match execute_provider(&routed, attempt_idx).await {
            Ok(dispatch) => return Ok(dispatch),
            Err(err) if is_retryable_failover(&err) => last_error = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_error.unwrap_or_else(provider_failure))
}

async fn dispatch_single(body: &Value, failover_count: usize) -> Result<Response, RouteError> {
    let created = crate::now_unix_seconds();
    let include_usage = body["stream_options"]["include_usage"] == true;
    let streaming = body["stream"] == true;
    match execute_provider(body, failover_count).await? {
        ProviderDispatch::CacheHit {
            model_id,
            hit,
            trace,
            failover_count,
        } => {
            let response = if streaming {
                crate::chat_stream::cached_stream_response(&hit, created, include_usage)
            } else {
                completion_response(
                    hit.id,
                    &hit.model,
                    ProviderCompletion {
                        content: hit.content,
                        reasoning: hit.reasoning,
                        tool_calls: Vec::new(),
                        finish: Finish::Stop,
                        usage: Usage::default(),
                    },
                    created,
                )
            };
            Ok(provider_headers(
                completion_headers(response, trace, Some(true), 0),
                &model_id,
                failover_count,
            ))
        }
        ProviderDispatch::Completed {
            model_id,
            completion,
            trace,
            cache_miss,
            failover_count,
        } => {
            let response =
                completion_response(completion_id(created), &model_id, completion, created);
            Ok(provider_headers(
                completion_headers(response, trace, cache_miss, 0),
                &model_id,
                failover_count,
            ))
        }
        ProviderDispatch::Streaming(stream) => {
            let ProviderStream {
                model,
                input,
                response,
                attempt,
                started,
                cache,
                cache_miss,
                failover_count,
            } = *stream;
            let model_id = model.id.clone();
            let trace = cache.trace.id();
            let stream = stream_response(
                response,
                model,
                input,
                attempt,
                completion_id(created),
                created,
                started,
                cache,
            );
            Ok(provider_headers(
                completion_headers(stream, trace, cache_miss, 0),
                &model_id,
                failover_count,
            ))
        }
    }
}

fn prepare_workbench_provider_body(raw: &Value) -> Result<Value, RouteError> {
    let turns = raw["messages"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| invalid_request("messages must be a non-empty array"))?;
    let mut normalized = Vec::with_capacity(turns.len() + 2);
    for key in ["systemPrompt", "continuationContext"] {
        if let Some(text) = raw[key].as_str().filter(|text| !text.trim().is_empty()) {
            normalized.push(json!({"role": "system", "content": text}));
        }
    }
    for turn in turns {
        let Some(role) = turn["role"].as_str() else {
            return Err(invalid_request("A message is missing its role"));
        };
        let mut parts: Vec<Value> = Vec::new();
        if let Some(text) = turn["content"].as_str().filter(|text| !text.is_empty()) {
            parts.push(json!({"type": "text", "text": text}));
        } else if let Some(existing) = turn["content"].as_array() {
            parts.extend(existing.iter().cloned());
        }
        if let Some(attachments) = turn["attachments"].as_array() {
            for att in attachments {
                if let Some(image_data) = att["imageData"]
                    .as_str()
                    .filter(|s| s.starts_with("data:image/"))
                {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": image_data},
                    }));
                } else if let Some(text) = att["text"].as_str().filter(|s| !s.trim().is_empty()) {
                    let name = att["name"].as_str().unwrap_or("attachment");
                    parts.push(json!({
                        "type": "text",
                        "text": format!("\n[Attachment: {name}]\n{text}"),
                    }));
                }
            }
        }
        let has_image = parts.iter().any(|part| part["type"] == "image_url");
        let content = if has_image {
            Value::Array(parts)
        } else {
            let text: String = parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect();
            Value::String(text)
        };
        let mut msg = json!({"role": role, "content": content});
        if let Some(project_id) = turn["projectId"].as_str().filter(|s| !s.is_empty()) {
            msg["projectId"] = json!(project_id);
        }
        normalized.push(msg);
    }
    let mut body = json!({
        "model": raw["model"],
        "messages": normalized,
        "stream": raw["stream"] == true,
    });
    for key in [
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "stop",
        "privacy",
        "routingPriority",
        "maxEstimatedCostUsd",
        "fallbackModels",
        "projectId",
        "activeProjectId",
        "memoryScope",
        "semanticCacheEnabled",
        "contextSummary",
        "context_summary",
        "localRagEnabled",
    ] {
        if let Some(value) = raw.get(key).filter(|v| !v.is_null()) {
            body[key] = value.clone();
        }
    }
    Ok(body)
}

/// Serve Workbench `POST /api/chat` when the selected model is a configured
/// multi-provider model (`openai/*`, `anthropic/*`, `gemini/*`, `vllm/*`,
/// `ollama/*`, `deepseek/*`) or `route/auto`.
pub(crate) async fn workbench_chat(raw: &Value, root: &std::path::Path) -> Response {
    let body = match prepare_workbench_provider_body(raw) {
        Ok(body) => body,
        Err((status, Json(err))) => {
            let message = err["error"]["message"]
                .as_str()
                .unwrap_or("Invalid request");
            let code = err["error"]["code"].as_str().unwrap_or("invalid_payload");
            return (status, Json(json!({"error": message, "code": code}))).into_response();
        }
    };
    if body["model"] == AUTO_MODEL {
        let (mut routed, candidates) = match resolve_auto_candidates(&body).await {
            Ok(resolved) => resolved,
            Err((status, Json(err))) => {
                let message = err["error"]["message"]
                    .as_str()
                    .unwrap_or("No eligible model");
                let code = err["error"]["code"].as_str().unwrap_or("NO_ELIGIBLE_MODEL");
                return (status, Json(json!({"error": message, "code": code}))).into_response();
            }
        };
        let mut last_error: Option<RouteError> = None;
        for (attempt_idx, candidate) in candidates.into_iter().enumerate() {
            if candidate.starts_with("llama/") {
                let mut local_raw = raw.clone();
                local_raw["model"] = json!(candidate);
                return crate::native_llama::workbench_chat(&local_raw, root).await;
            }
            routed["model"] = json!(candidate);
            match execute_provider(&routed, attempt_idx).await {
                Ok(dispatch) => return render_workbench_dispatch(dispatch, raw["stream"] == true),
                Err(err) if is_retryable_failover(&err) => last_error = Some(err),
                Err((status, Json(err))) => {
                    let message = err["error"]["message"].as_str().unwrap_or("Provider error");
                    let code = err["error"]["code"]
                        .as_str()
                        .unwrap_or("PROVIDER_UNAVAILABLE");
                    return (status, Json(json!({"error": message, "code": code}))).into_response();
                }
            }
        }
        let (status, Json(err)) = last_error.unwrap_or_else(provider_failure);
        let message = err["error"]["message"].as_str().unwrap_or("Provider error");
        let code = err["error"]["code"]
            .as_str()
            .unwrap_or("PROVIDER_UNAVAILABLE");
        return (status, Json(json!({"error": message, "code": code}))).into_response();
    }

    match execute_with_auto_or_failover(&body).await {
        Ok(dispatch) => render_workbench_dispatch(dispatch, raw["stream"] == true),
        Err((status, Json(err))) => {
            let message = err["error"]["message"].as_str().unwrap_or("Provider error");
            let code = err["error"]["code"]
                .as_str()
                .unwrap_or("PROVIDER_UNAVAILABLE");
            (status, Json(json!({"error": message, "code": code}))).into_response()
        }
    }
}

fn render_workbench_dispatch(dispatch: ProviderDispatch, streaming: bool) -> Response {
    match dispatch {
        ProviderDispatch::CacheHit {
            model_id,
            hit,
            trace,
            failover_count,
        } => {
            let mut diagnostics = json!({
                "provider": model_id.split('/').next().unwrap_or("provider"),
                "model": model_id,
                "failoverCount": failover_count,
                "semanticCache": {"hit": true, "checked": true},
            });
            if let Some(id) = trace {
                diagnostics["traceId"] = json!(id);
            }
            let usage = Usage::default().wire();
            if !streaming {
                return Json(json!({
                    "id": hit.id,
                    "model": hit.model,
                    "content": hit.content,
                    "reasoning": hit.reasoning,
                    "usage": usage,
                    "diagnostics": diagnostics,
                }))
                .into_response();
            }
            let mut accumulator = ChatStreamAccumulator::new();
            accumulator.observe_id(Some(&json!(hit.id)));
            accumulator.observe_model(Some(&json!(hit.model)));
            accumulator.observe_usage(Some(&usage));
            let mut out = Vec::new();
            if !hit.reasoning.is_empty() {
                out.extend(encode_stream_event(
                    &accumulator.reasoning_delta(&hit.reasoning),
                ));
            }
            out.extend(encode_stream_event(
                &accumulator.content_delta(&hit.content),
            ));
            out.extend(encode_stream_event(&accumulator.done(diagnostics)));
            ndjson_response(Body::from(out))
        }
        ProviderDispatch::Completed {
            model_id,
            completion,
            trace,
            cache_miss,
            failover_count,
        } => {
            let mut diagnostics = json!({
                "provider": model_id.split('/').next().unwrap_or("provider"),
                "model": model_id,
                "failoverCount": failover_count,
            });
            if let Some(id) = trace {
                diagnostics["traceId"] = json!(id);
            }
            if cache_miss == Some(false) {
                diagnostics["semanticCache"] = json!({"hit": false, "checked": true});
            }
            Json(json!({
                "id": completion_id(crate::now_unix_seconds()),
                "model": model_id,
                "content": completion.content,
                "reasoning": completion.reasoning,
                "usage": completion.usage.wire(),
                "diagnostics": diagnostics,
            }))
            .into_response()
        }
        ProviderDispatch::Streaming(stream) => {
            let ProviderStream {
                model,
                response,
                attempt,
                started,
                cache,
                cache_miss,
                failover_count,
                ..
            } = *stream;
            workbench_stream_response(
                response,
                model,
                attempt,
                started,
                cache,
                cache_miss,
                failover_count,
            )
        }
    }
}

fn workbench_stream_response(
    response: reqwest::Response,
    model: ProviderModel,
    attempt: ProviderAttempt,
    started: Instant,
    cache: ProviderCache,
    cache_miss: Option<bool>,
    failover_count: usize,
) -> Response {
    let provider_name = model.id.split('/').next().unwrap_or("provider").to_string();
    let stream = async_stream::stream! {
        let bytes = crate::native_llama::bounded_body(response, BODY_LIMIT);
        futures_util::pin_mut!(bytes);
        let mut decoder = StreamState::default();
        let mut pending = Vec::new();
        let mut data = String::new();
        let mut content = String::new();
        let mut bad_stream = false;
        let mut accumulator = ChatStreamAccumulator::new();
        accumulator.observe_model(Some(&json!(model.id)));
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
                if let Some(chunk_data) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(chunk_data.strip_prefix(' ').unwrap_or(chunk_data));
                    if data.len() > EVENT_LIMIT {
                        bad_stream = true;
                        break 'read;
                    }
                } else if line.is_empty() && !data.is_empty() {
                    match decoder.apply(model.protocol, &data) {
                        Ok(deltas) => {
                            for delta in deltas {
                                match delta {
                                    StreamDelta::Text(text) => {
                                        content.push_str(&text);
                                        yield Ok::<Bytes, std::io::Error>(Bytes::from(
                                            encode_stream_event(&accumulator.content_delta(&text)),
                                        ));
                                    }
                                    StreamDelta::Reasoning(text) => {
                                        yield Ok(Bytes::from(
                                            encode_stream_event(&accumulator.reasoning_delta(&text)),
                                        ));
                                    }
                                    StreamDelta::ToolCallStart { .. }
                                    | StreamDelta::ToolCallArgsDelta { .. } => {}
                                }
                            }
                        }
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
        let completed = !bad_stream
            && !content.is_empty()
            && (decoder.complete
                || (model.protocol == Protocol::GenerateContent
                    && decoder.finish.is_some()
                    && pending.is_empty()
                    && data.is_empty()));
        attempt.settle(completed.then(|| started.elapsed()));
        if completed {
            let finish = decoder.finish.unwrap_or(Finish::Stop);
            let usage_wire = decoder.usage.wire();
            accumulator.observe_usage(Some(&usage_wire));
            accumulator.observe_finish_reason(Some(&json!(finish.as_str())));
            let cacheable = cache.eligible && finish == Finish::Stop;
            let trace = record_provider_completion(
                cache,
                &model.id,
                decoder.usage,
                cacheable.then_some(content),
                false,
            )
            .await;
            let mut diagnostics = json!({
                "provider": provider_name,
                "model": model.id,
                "failoverCount": failover_count,
            });
            if let Some(id) = trace {
                diagnostics["traceId"] = json!(id);
            }
            if cache_miss == Some(false) {
                diagnostics["semanticCache"] = json!({"hit": false, "checked": true});
            }
            yield Ok(Bytes::from(encode_stream_event(&accumulator.done(diagnostics))));
        } else {
            let message = "The model provider stream ended without a completion";
            cache.trace.record(Value::Null, false, message.into()).await;
            yield Ok(Bytes::from(encode_stream_event(&ChatEvent::Error {
                error: message.to_string(),
                code: "PROVIDER_UNAVAILABLE".to_string(),
            })));
        }
    };
    ndjson_response(Body::from_stream(stream))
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

fn completion_response(
    id: String,
    model: &str,
    completion: ProviderCompletion,
    created: i64,
) -> Response {
    let mut message = if completion.tool_calls.is_empty() {
        json!({"role": "assistant", "content": completion.content})
    } else {
        json!({
            "role": "assistant",
            "content": if completion.content.is_empty() { Value::Null } else { json!(completion.content) },
            "tool_calls": completion.tool_calls.iter().map(crate::provider_protocol::ToolCall::openai_wire).collect::<Vec<_>>(),
        })
    };
    if !completion.reasoning.is_empty() {
        message["reasoning_content"] = json!(completion.reasoning);
    }
    Json(json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": completion.finish.as_str()}],
        "usage": completion.usage.wire(),
    }))
    .into_response()
}

#[allow(clippy::too_many_arguments)]
fn stream_response(
    response: reqwest::Response,
    model: ProviderModel,
    input: ProviderRequest,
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
        let mut saw_tool_calls = false;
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
                if let Some(chunk_data) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(chunk_data.strip_prefix(' ').unwrap_or(chunk_data));
                    if data.len() > EVENT_LIMIT {
                        bad_stream = true;
                        break 'read;
                    }
                } else if line.is_empty() && !data.is_empty() {
                    match decoder.apply(model.protocol, &data) {
                        Ok(deltas) => {
                            for delta in deltas {
                                match delta {
                                    StreamDelta::Text(text) => {
                                        content.push_str(&text);
                                        yield Ok(Bytes::from(encoder.content_frame(&text)));
                                    }
                                    StreamDelta::Reasoning(text) => {
                                        yield Ok(Bytes::from(encoder.reasoning_frame(&text)));
                                    }
                                    StreamDelta::ToolCallStart { index, id, name } => {
                                        saw_tool_calls = true;
                                        yield Ok(Bytes::from(
                                            encoder.tool_call_start_frame(index, &id, &name),
                                        ));
                                    }
                                    StreamDelta::ToolCallArgsDelta { index, arguments } => {
                                        saw_tool_calls = true;
                                        yield Ok(Bytes::from(
                                            encoder.tool_call_args_frame(index, &arguments),
                                        ));
                                    }
                                }
                            }
                        }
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
        let completed = !bad_stream
            && (!content.is_empty() || saw_tool_calls)
            && (decoder.complete
                || (model.protocol == Protocol::GenerateContent
                    && decoder.finish.is_some()
                    && pending.is_empty()
                    && data.is_empty()));
        attempt.settle(completed.then(|| started.elapsed()));
        if completed {
            let finish = decoder.finish.unwrap_or(Finish::Stop);
            let cacheable = cache.eligible && finish == Finish::Stop && !saw_tool_calls;
            record_provider_completion(
                cache,
                &model.id,
                decoder.usage,
                cacheable.then_some(content),
                false,
            )
            .await;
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

pub(crate) async fn record_provider_completion(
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

pub(crate) fn completion_id(created: i64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_origin_requires_opt_in_and_blocks_private_ips() {
        assert!(provider_origin("https://api.openai.com", Some("api.openai.com")).is_some());
        assert!(provider_origin("http://127.0.0.1:9000", Some("api.openai.com")).is_some());
        assert!(provider_origin("https://10.0.0.5", Some("api.openai.com")).is_none());
        assert!(provider_origin("https://169.254.169.254", Some("api.openai.com")).is_none());
        let base = Url::parse("https://proxy.example.com/openai").unwrap();
        assert_eq!(
            join_origin_path(&base, "/v1/responses").as_str(),
            "https://proxy.example.com/openai/v1/responses"
        );
    }

    #[test]
    fn workbench_payload_converts_image_attachments_to_multimodal_parts() {
        let raw = json!({
            "model": "openai/gpt-5",
            "systemPrompt": "Be helpful.",
            "stream": true,
            "messages": [{
                "role": "user",
                "content": "Describe this",
                "attachments": [{"name": "pic.png", "imageData": "data:image/png;base64,AAAA"}]
            }]
        });
        let converted = prepare_workbench_provider_body(&raw).unwrap();
        assert_eq!(converted["messages"][0]["role"], "system");
        assert_eq!(converted["messages"][1]["content"][0]["type"], "text");
        assert_eq!(converted["messages"][1]["content"][1]["type"], "image_url");
    }
}

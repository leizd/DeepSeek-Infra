//! Native Rust outbound A2A peer client, Agent Card discovery, REST routes
//! (`/api/a2a/peers*`), and `a2a__<peer>` tool bridging for LangGraph, CrewAI,
//! ADK, and other A2A v1.0 / v0.3.0 external agents.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::Path as AxumPath;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::tool_policy::{
    AuditSink, ToolAuditPaths, ToolPolicy, build_external_audit_entry, normalized_args_hash,
    sanitize_external_text,
};
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::backup_catalog_routes::utc_iso_from_unix;
use crate::mcp_status_routes::{env_bool, env_int_clamped};

const PEER_CACHE_TTL_SECONDS: u64 = 60;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_POLL_ROUNDS: usize = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerProtocol {
    Auto,
    V1,
    V03,
}

impl PeerProtocol {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("1.0" | "1") => Self::V1,
            Some("0.3" | "0.3.0") => Self::V03,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone)]
struct PeerConfig {
    name: String,
    safe_name: String,
    bridged_tool: String,
    url: String,
    protocol: PeerProtocol,
    auth_token: Option<String>,
    timeout_seconds: i64,
    agent_card_path: Option<String>,
}

#[derive(Clone)]
struct DiscoveredPeer {
    config: PeerConfig,
    rpc_url: String,
    negotiated_version: String,
    streaming: bool,
    card: Option<Value>,
    available: bool,
    last_error: String,
    last_latency_ms: u64,
    last_refresh_at: String,
}

#[derive(Clone, Default)]
struct PeerCircuit {
    consecutive_failures: i64,
    open_until: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PeerEnvKey {
    enabled: bool,
    peers_raw: String,
    default_timeout: i64,
    cb_failures: i64,
    cb_reset_secs: i64,
    allow_private_http: bool,
}

impl PeerEnvKey {
    fn from_env() -> Self {
        let peers_raw = std::env::var("A2A_EXTERNAL_PEERS").unwrap_or_default();
        let default_enabled = !peers_raw.trim().is_empty();
        Self {
            enabled: env_bool("A2A_CLIENT_ENABLED", default_enabled),
            peers_raw,
            default_timeout: env_int_clamped("A2A_CLIENT_TIMEOUT_SECONDS", 45, 1, 600),
            cb_failures: env_int_clamped("A2A_CLIENT_CIRCUIT_BREAKER_FAILURES", 3, 1, 20),
            cb_reset_secs: env_int_clamped("A2A_CLIENT_CIRCUIT_BREAKER_RESET_SECONDS", 60, 1, 3600),
            allow_private_http: env_bool("A2A_CLIENT_ALLOW_PRIVATE_HTTP", false),
        }
    }
}

struct PeerRegistry {
    env_key: PeerEnvKey,
    refreshed_at: Option<Instant>,
    peers: HashMap<String, DiscoveredPeer>,
    by_tool: HashMap<String, String>,
    circuits: HashMap<String, PeerCircuit>,
}

static PEER_REGISTRY: OnceLock<Mutex<Option<PeerRegistry>>> = OnceLock::new();

pub fn router() -> Router {
    Router::new()
        .route("/api/a2a/peers", get(api_list_peers))
        .route(
            "/api/a2a/peers/:peer_name/delegate",
            post(api_delegate_peer),
        )
        .route(
            "/api/a2a/peers/:peer_name/tasks/:task_id",
            get(api_get_peer_task),
        )
        .route(
            "/api/a2a/peers/:peer_name/tasks/:task_id/cancel",
            post(api_cancel_peer_task),
        )
}

fn now_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc_iso_from_unix(secs)
}

fn safe_peer_name(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn validate_peer_url(raw: &str, allow_private_http: bool) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "Invalid peer URL".to_string())?;
    let Some(host) = url.host_str() else {
        return Err("Peer URL must include a host".to_string());
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Peer URL must not embed credentials".to_string());
    }
    if url.fragment().is_some() {
        return Err("Peer URL must not include a fragment".to_string());
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_host(host) || allow_private_http => Ok(url),
        "http" => Err("Remote A2A peer URLs require HTTPS (set A2A_CLIENT_ALLOW_PRIVATE_HTTP=true to allow private HTTP)".to_string()),
        _ => Err("Peer URL must use http or https".to_string()),
    }
}

fn parse_configured_peers(env_key: &PeerEnvKey) -> Vec<PeerConfig> {
    if !env_key.enabled || env_key.peers_raw.trim().is_empty() {
        return Vec::new();
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&env_key.peers_raw) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut peers = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(raw_url) = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(validated) = validate_peer_url(raw_url, env_key.allow_private_http) else {
            continue;
        };
        let safe = safe_peer_name(name);
        if safe.is_empty() || !seen.insert(safe.clone()) {
            continue;
        }
        let timeout_seconds = obj
            .get("timeoutSeconds")
            .and_then(Value::as_i64)
            .map(|t| t.clamp(1, 600))
            .unwrap_or(env_key.default_timeout);
        let auth_token = obj
            .get("authToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                obj.get("authTokenEnv")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|env_name| std::env::var(env_name).ok())
                    .map(|val| val.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        let agent_card_path = obj
            .get("agentCardPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with('/'))
            .map(str::to_owned);
        let protocol = PeerProtocol::from_raw(obj.get("protocolVersion").and_then(Value::as_str));
        peers.push(PeerConfig {
            name: name.to_owned(),
            bridged_tool: format!("a2a__{safe}"),
            safe_name: safe,
            url: validated.as_str().trim_end_matches('/').to_string(),
            protocol,
            auth_token,
            timeout_seconds,
            agent_card_path,
        });
    }
    peers
}

fn build_http_client(peer: &PeerConfig) -> Result<Client, String> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(peer.timeout_seconds.max(1) as u64))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none());
    if let Ok(url) = Url::parse(&peer.url) {
        if url.host_str().is_some_and(is_loopback_host) {
            builder = builder.no_proxy();
        }
    }
    if let Some(token) = peer.auth_token.as_deref() {
        let mut header_val = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "Invalid peer bearer token".to_string())?;
        header_val.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, header_val);
        builder = builder.default_headers(headers);
    }
    builder.build().map_err(|err| err.to_string())
}

fn discovery_urls(peer: &PeerConfig) -> Vec<String> {
    let Ok(parsed) = Url::parse(&peer.url) else {
        return Vec::new();
    };
    let origin = parsed.origin().ascii_serialization();
    let mut candidates = Vec::new();
    if let Some(custom) = peer.agent_card_path.as_deref() {
        candidates.push(format!("{origin}{custom}"));
    }
    let path = parsed.path().trim_end_matches('/');
    if !path.is_empty() && path != "/" && !path.ends_with(".json") {
        candidates.push(format!("{origin}{path}/.well-known/agent-card.json"));
    }
    candidates.push(format!("{origin}/.well-known/agent-card.json"));
    candidates.push(format!("{origin}/.well-known/agent.json"));
    candidates
}

fn extract_card_endpoint(
    peer: &PeerConfig,
    card: &Value,
    allow_private_http: bool,
) -> Result<(String, String, bool), String> {
    let streaming = card["capabilities"]["streaming"].as_bool().unwrap_or(false);
    if let Some(interfaces) = card.get("supportedInterfaces").and_then(Value::as_array) {
        for iface in interfaces {
            let binding = iface["protocolBinding"]
                .as_str()
                .unwrap_or("")
                .to_ascii_uppercase();
            let version = iface["protocolVersion"].as_str().unwrap_or("1.0");
            if let Some(url) = iface["url"].as_str() {
                if (binding.is_empty() || binding == "JSONRPC")
                    && (peer.protocol != PeerProtocol::V03)
                {
                    let valid = validate_peer_url(url, allow_private_http)?;
                    let negotiated = if version.starts_with('1') {
                        "1.0".to_string()
                    } else {
                        version.to_string()
                    };
                    return Ok((valid.to_string(), negotiated, streaming));
                }
            }
        }
    }
    if let Some(url) = card.get("url").and_then(Value::as_str) {
        let valid = validate_peer_url(url, allow_private_http)?;
        let version = match peer.protocol {
            PeerProtocol::V1 => "1.0".to_string(),
            PeerProtocol::V03 => "0.3.0".to_string(),
            PeerProtocol::Auto => card["protocolVersion"]
                .as_str()
                .unwrap_or("0.3.0")
                .to_string(),
        };
        return Ok((valid.to_string(), version, streaming));
    }
    let fallback_version = match peer.protocol {
        PeerProtocol::V03 => "0.3.0",
        PeerProtocol::V1 | PeerProtocol::Auto => "1.0",
    };
    Ok((peer.url.clone(), fallback_version.to_string(), streaming))
}

async fn discover_peer(peer: &PeerConfig, allow_private_http: bool) -> DiscoveredPeer {
    let started = Instant::now();
    let ts = now_utc_iso();
    let client = match build_http_client(peer) {
        Ok(c) => c,
        Err(err) => {
            return DiscoveredPeer {
                config: peer.clone(),
                rpc_url: peer.url.clone(),
                negotiated_version: match peer.protocol {
                    PeerProtocol::V03 => "0.3.0".to_string(),
                    _ => "1.0".to_string(),
                },
                streaming: false,
                card: None,
                available: false,
                last_error: err,
                last_latency_ms: 0,
                last_refresh_at: ts,
            };
        }
    };
    let requested_version = match peer.protocol {
        PeerProtocol::V03 => "0.3.0",
        PeerProtocol::V1 | PeerProtocol::Auto => "1.0",
    };
    let mut last_error = String::new();
    for candidate in discovery_urls(peer) {
        let mut req = client
            .get(&candidate)
            .header("Accept", "application/json")
            .header("A2A-Version", requested_version);
        if peer.protocol == PeerProtocol::Auto {
            req = req.header("User-Agent", "deepseek-infra-a2a-client/5.0");
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(bytes) = resp.bytes().await {
                    if bytes.len() <= MAX_RESPONSE_BYTES {
                        if let Ok(card) = serde_json::from_slice::<Value>(&bytes) {
                            if card.is_object()
                                && (card.get("supportedInterfaces").is_some()
                                    || card.get("url").is_some()
                                    || card.get("name").is_some())
                            {
                                match extract_card_endpoint(peer, &card, allow_private_http) {
                                    Ok((rpc_url, negotiated_version, streaming)) => {
                                        return DiscoveredPeer {
                                            config: peer.clone(),
                                            rpc_url,
                                            negotiated_version,
                                            streaming,
                                            card: Some(card),
                                            available: true,
                                            last_error: String::new(),
                                            last_latency_ms: started.elapsed().as_millis() as u64,
                                            last_refresh_at: ts,
                                        };
                                    }
                                    Err(err) => {
                                        last_error = err;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(resp) => {
                last_error = format!("Discovery HTTP {}", resp.status().as_u16());
            }
            Err(err) => {
                last_error = format!("Discovery error: {err}");
            }
        }
    }
    DiscoveredPeer {
        config: peer.clone(),
        rpc_url: peer.url.clone(),
        negotiated_version: requested_version.to_string(),
        streaming: false,
        card: None,
        available: false,
        last_error,
        last_latency_ms: started.elapsed().as_millis() as u64,
        last_refresh_at: ts,
    }
}

async fn refresh_peers(force: bool) -> Vec<(DiscoveredPeer, f64)> {
    let env_key = PeerEnvKey::from_env();
    let needs_refresh = if force {
        true
    } else {
        let cell = PEER_REGISTRY.get_or_init(|| Mutex::new(None));
        let guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(reg) if reg.env_key == env_key => reg
                .refreshed_at
                .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(PEER_CACHE_TTL_SECONDS)),
            _ => true,
        }
    };
    if needs_refresh {
        let configs = parse_configured_peers(&env_key);
        let mut discovered_map = HashMap::new();
        let mut by_tool = HashMap::new();
        let mut outcomes = Vec::new();
        for cfg in &configs {
            let discovered = discover_peer(cfg, env_key.allow_private_http).await;
            outcomes.push((cfg.safe_name.clone(), discovered.available));
            by_tool.insert(cfg.bridged_tool.clone(), cfg.safe_name.clone());
            discovered_map.insert(cfg.safe_name.clone(), discovered);
        }
        let cell = PEER_REGISTRY.get_or_init(|| Mutex::new(None));
        let mut guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut circuits = match guard.take() {
            Some(prev) if prev.env_key == env_key => prev.circuits,
            _ => HashMap::new(),
        };
        for (name, ok) in outcomes {
            update_circuit_entry(
                &mut circuits,
                &name,
                ok,
                env_key.cb_failures,
                env_key.cb_reset_secs,
            );
        }
        *guard = Some(PeerRegistry {
            env_key,
            refreshed_at: Some(Instant::now()),
            peers: discovered_map,
            by_tool,
            circuits,
        });
    }
    let cell = PEER_REGISTRY.get_or_init(|| Mutex::new(None));
    let guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(reg) = guard.as_ref() else {
        return Vec::new();
    };
    let mut list: Vec<(DiscoveredPeer, f64)> = reg
        .peers
        .values()
        .map(|peer| {
            let open_secs = reg
                .circuits
                .get(&peer.config.safe_name)
                .and_then(|c| c.open_until)
                .and_then(|until| until.checked_duration_since(Instant::now()))
                .map_or(0.0, |d| d.as_secs_f64());
            (peer.clone(), open_secs)
        })
        .collect();
    list.sort_by(|a, b| a.0.config.name.cmp(&b.0.config.name));
    list
}

fn update_circuit_entry(
    circuits: &mut HashMap<String, PeerCircuit>,
    peer_key: &str,
    ok: bool,
    cb_failures: i64,
    cb_reset_secs: i64,
) {
    let state = circuits.entry(peer_key.to_string()).or_default();
    if ok {
        state.consecutive_failures = 0;
        state.open_until = None;
    } else {
        state.consecutive_failures += 1;
        if state.consecutive_failures >= cb_failures {
            state.open_until =
                Some(Instant::now() + Duration::from_secs(cb_reset_secs.max(1) as u64));
        }
    }
}

fn record_peer_outcome(peer_key: &str, ok: bool) {
    let env_key = PeerEnvKey::from_env();
    let cell = PEER_REGISTRY.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(reg) = guard.as_mut() else {
        return;
    };
    if reg.env_key != env_key {
        return;
    }
    update_circuit_entry(
        &mut reg.circuits,
        peer_key,
        ok,
        env_key.cb_failures,
        env_key.cb_reset_secs,
    );
}

async fn resolve_peer(name_or_tool: &str) -> Result<(DiscoveredPeer, bool), String> {
    let _ = refresh_peers(false).await;
    let key = name_or_tool
        .trim()
        .strip_prefix("a2a__")
        .map(safe_peer_name)
        .unwrap_or_else(|| safe_peer_name(name_or_tool));
    let cell = PEER_REGISTRY.get_or_init(|| Mutex::new(None));
    let guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(reg) = guard.as_ref() else {
        return Err(format!("Unknown A2A peer '{name_or_tool}'"));
    };
    let resolved_key = reg.by_tool.get(name_or_tool).cloned().unwrap_or(key);
    let Some(peer) = reg.peers.get(&resolved_key).cloned() else {
        return Err(format!("Unknown A2A peer '{name_or_tool}'"));
    };
    let circuit_open = reg
        .circuits
        .get(&peer.config.safe_name)
        .and_then(|c| c.open_until)
        .is_some_and(|until| Instant::now() < until);
    Ok((peer, circuit_open))
}

fn normalize_state(raw: &str) -> &'static str {
    match raw {
        "submitted" | "TASK_STATE_SUBMITTED" => "submitted",
        "working" | "TASK_STATE_WORKING" => "working",
        "completed" | "TASK_STATE_COMPLETED" => "completed",
        "failed" | "TASK_STATE_FAILED" => "failed",
        "canceled" | "TASK_STATE_CANCELED" => "canceled",
        "canceling" => "canceling",
        "rejected" | "TASK_STATE_REJECTED" => "rejected",
        "input-required" | "TASK_STATE_INPUT_REQUIRED" => "input-required",
        "auth-required" | "TASK_STATE_AUTH_REQUIRED" => "auth-required",
        _ => "unknown",
    }
}

fn extract_parts_text(parts: &[Value]) -> String {
    let mut out = Vec::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !text.trim().is_empty() {
                out.push(text.to_string());
            }
        } else if let Some(data) = part.get("data") {
            if let Ok(encoded) = serde_json::to_string(data) {
                out.push(encoded);
            }
        }
    }
    out.join("\n")
}

fn extract_task_answer(task: &Value) -> String {
    if let Some(artifacts) = task.get("artifacts").and_then(Value::as_array) {
        let mut texts = Vec::new();
        for artifact in artifacts {
            if let Some(parts) = artifact.get("parts").and_then(Value::as_array) {
                let text = extract_parts_text(parts);
                if !text.is_empty() {
                    texts.push(text);
                }
            }
        }
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    if let Some(msg) = task.get("status").and_then(|s| s.get("message")) {
        if let Some(parts) = msg.get("parts").and_then(Value::as_array) {
            let text = extract_parts_text(parts);
            if !text.is_empty() {
                return text;
            }
        }
    }
    if let Some(history) = task.get("history").and_then(Value::as_array) {
        for msg in history.iter().rev() {
            let role = msg["role"].as_str().unwrap_or("");
            if matches!(role, "agent" | "ROLE_AGENT" | "assistant") {
                if let Some(parts) = msg.get("parts").and_then(Value::as_array) {
                    let text = extract_parts_text(parts);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
        }
    }
    String::new()
}

fn parse_sse_frames(raw: &str) -> Vec<Value> {
    let normalized = raw.replace("\r\n", "\n");
    let mut frames = Vec::new();
    for block in normalized.split("\n\n") {
        let mut data_lines = Vec::new();
        for line in block.split('\n') {
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start());
            }
        }
        if data_lines.is_empty() {
            continue;
        }
        let joined = data_lines.join("\n");
        if let Ok(parsed) = serde_json::from_str::<Value>(&joined) {
            if parsed.is_object() {
                frames.push(parsed);
            }
        }
    }
    frames
}

async fn post_jsonrpc(
    client: &Client,
    peer: &DiscoveredPeer,
    payload: &Value,
    expect_sse: bool,
) -> Result<(String, Vec<u8>), String> {
    let accept = if expect_sse {
        "text/event-stream, application/json"
    } else {
        "application/json, text/event-stream"
    };
    let response = client
        .post(&peer.rpc_url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, accept)
        .header("A2A-Version", &peer.negotiated_version)
        .body(serde_json::to_vec(payload).unwrap_or_default())
        .send()
        .await
        .map_err(|err| format!("A2A peer '{}' unreachable: {err}", peer.config.name))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !status.is_success() {
        return Err(format!(
            "A2A peer '{}' returned HTTP {}",
            peer.config.name,
            status.as_u16()
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|err| format!("A2A peer '{}' read error: {err}", peer.config.name))?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(format!(
            "A2A peer '{}' exceeded maximum response size",
            peer.config.name
        ));
    }
    Ok((content_type, bytes.to_vec()))
}

struct DelegateRequest {
    text: String,
    context_id: Option<String>,
    data: Option<Value>,
    stream: bool,
}

async fn delegate_to_peer(peer: &DiscoveredPeer, req: &DelegateRequest) -> Result<Value, String> {
    let client = build_http_client(&peer.config)?;
    let is_v1 = peer.negotiated_version.starts_with('1');
    let use_stream = req.stream && peer.streaming;
    let msg_id = format!(
        "msg_{}",
        SystemEntropy.new_id().unwrap_or_else(|_| format!(
            "{:x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        ))
    );
    let mut parts = Vec::new();
    if !req.text.trim().is_empty() {
        if is_v1 {
            parts.push(json!({"text": req.text}));
        } else {
            parts.push(json!({"kind": "text", "text": req.text}));
        }
    }
    if let Some(data) = &req.data {
        if is_v1 {
            parts.push(json!({"data": data}));
        } else {
            let encoded = serde_json::to_string(data).unwrap_or_default();
            parts.push(json!({"kind": "text", "text": encoded}));
        }
    }
    if parts.is_empty() {
        return Err("text or data is required".to_string());
    }
    let mut message = json!({
        "role": if is_v1 { "ROLE_USER" } else { "user" },
        "messageId": msg_id,
        "parts": parts,
    });
    if let Some(ctx) = req
        .context_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        message["contextId"] = json!(ctx);
    }
    let method = match (is_v1, use_stream) {
        (true, true) => "SendStreamingMessage",
        (true, false) => "SendMessage",
        (false, true) => "message/stream",
        (false, false) => "message/send",
    };
    let mut params = json!({"message": message});
    if let Some(ctx) = req
        .context_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_v1 {
            params["contextId"] = json!(ctx);
        }
    }
    if is_v1 {
        params["configuration"] = json!({"returnImmediately": false});
    }
    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let started = Instant::now();
    let (content_type, raw) = post_jsonrpc(&client, peer, &rpc_body, use_stream).await?;
    let mut task_id = String::new();
    let mut context_id = req.context_id.clone().unwrap_or_default();
    let mut state = "unknown".to_string();
    let mut answer_parts: Vec<String> = Vec::new();
    let mut artifacts: Vec<Value> = Vec::new();
    let mut events_count = 0usize;

    if content_type.contains("text/event-stream") {
        let text = std::str::from_utf8(&raw).map_err(|_| "Invalid UTF-8 SSE body".to_string())?;
        let frames = parse_sse_frames(text);
        events_count = frames.len();
        for frame in frames {
            if let Some(err) = frame.get("error") {
                let msg = err["message"].as_str().unwrap_or("A2A peer stream error");
                return Err(msg.to_string());
            }
            let res = &frame["result"];
            if let Some(task) = res.get("task").filter(|v| v.is_object()) {
                if let Some(id) = task["id"].as_str() {
                    task_id = id.to_string();
                }
                if let Some(ctx) = task["contextId"].as_str() {
                    context_id = ctx.to_string();
                }
                if let Some(st) = task["status"]["state"].as_str() {
                    state = normalize_state(st).to_string();
                }
            } else if res["kind"] == "task" {
                if let Some(id) = res["id"].as_str() {
                    task_id = id.to_string();
                }
                if let Some(ctx) = res["contextId"].as_str() {
                    context_id = ctx.to_string();
                }
                if let Some(st) = res["status"]["state"].as_str() {
                    state = normalize_state(st).to_string();
                }
            }
            if let Some(update) = res.get("statusUpdate").filter(|v| v.is_object()) {
                if let Some(id) = update["taskId"].as_str() {
                    task_id = id.to_string();
                }
                if let Some(ctx) = update["contextId"].as_str() {
                    context_id = ctx.to_string();
                }
                if let Some(st) = update["status"]["state"].as_str() {
                    state = normalize_state(st).to_string();
                }
            } else if res["kind"] == "status-update" {
                if let Some(st) = res["status"]["state"].as_str() {
                    state = normalize_state(st).to_string();
                }
            }
            if let Some(art_update) = res.get("artifactUpdate").filter(|v| v.is_object()) {
                if let Some(artifact) = art_update.get("artifact") {
                    if art_update["lastChunk"] == true || artifact["name"] != "progress" {
                        if let Some(parts) = artifact["parts"].as_array() {
                            let piece = extract_parts_text(parts);
                            if !piece.is_empty() {
                                answer_parts.push(piece);
                            }
                        }
                        artifacts.push(artifact.clone());
                    }
                }
            } else if res["kind"] == "artifact-update" {
                if let Some(artifact) = res.get("artifact") {
                    if res["final"] == true || artifact["name"] != "progress" {
                        if let Some(parts) = artifact["parts"].as_array() {
                            let piece = extract_parts_text(parts);
                            if !piece.is_empty() {
                                answer_parts.push(piece);
                            }
                        }
                        artifacts.push(artifact.clone());
                    }
                }
            }
        }
    } else {
        let parsed: Value = serde_json::from_slice(&raw)
            .map_err(|_| format!("A2A peer '{}' returned invalid JSON", peer.config.name))?;
        if let Some(err) = parsed.get("error") {
            let msg = err["message"].as_str().unwrap_or("A2A peer RPC error");
            return Err(msg.to_string());
        }
        let result = &parsed["result"];
        let mut task = if let Some(inner) = result.get("task").filter(|v| v.is_object()) {
            inner.clone()
        } else {
            result.clone()
        };
        if let Some(id) = task["id"].as_str() {
            task_id = id.to_string();
        }
        if let Some(ctx) = task["contextId"].as_str() {
            context_id = ctx.to_string();
        }
        state = normalize_state(task["status"]["state"].as_str().unwrap_or("")).to_string();

        // For v0.3 async peers that return `submitted`/`working` immediately on `message/send`,
        // poll `tasks/get` briefly until settled or bounded limit reached.
        if !is_v1 && matches!(state.as_str(), "submitted" | "working") && !task_id.is_empty() {
            for _ in 0..MAX_POLL_ROUNDS {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Ok(polled) = get_peer_task_with_client(&client, peer, &task_id).await {
                    state = normalize_state(polled["status"]["state"].as_str().unwrap_or(""))
                        .to_string();
                    task = polled;
                    if !matches!(state.as_str(), "submitted" | "working") {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        let extracted = extract_task_answer(&task);
        if !extracted.is_empty() {
            answer_parts.push(extracted);
        }
        if let Some(list) = task.get("artifacts").and_then(Value::as_array) {
            artifacts = list.clone();
        }
    }

    let raw_answer = answer_parts.join("\n");
    let (sanitized_answer, redaction_count) = sanitize_external_text(&raw_answer);
    let latency_ms = started.elapsed().as_millis() as u64;
    Ok(json!({
        "ok": !matches!(state.as_str(), "failed" | "canceled" | "rejected"),
        "peer": peer.config.name,
        "protocolVersion": peer.negotiated_version,
        "taskId": task_id,
        "contextId": context_id,
        "state": state,
        "answer": sanitized_answer,
        "sanitized": redaction_count > 0,
        "redactionCount": redaction_count,
        "artifacts": artifacts,
        "eventsCount": events_count,
        "latencyMs": latency_ms,
    }))
}

async fn get_peer_task_with_client(
    client: &Client,
    peer: &DiscoveredPeer,
    task_id: &str,
) -> Result<Value, String> {
    let is_v1 = peer.negotiated_version.starts_with('1');
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": if is_v1 { "GetTask" } else { "tasks/get" },
        "params": {"id": task_id},
    });
    let (_, raw) = post_jsonrpc(client, peer, &payload, false).await?;
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("A2A peer '{}' returned invalid JSON", peer.config.name))?;
    if let Some(err) = parsed.get("error") {
        let msg = err["message"].as_str().unwrap_or("A2A GetTask error");
        return Err(msg.to_string());
    }
    Ok(parsed["result"].clone())
}

async fn cancel_peer_task_with_client(
    client: &Client,
    peer: &DiscoveredPeer,
    task_id: &str,
) -> Result<Value, String> {
    let is_v1 = peer.negotiated_version.starts_with('1');
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": if is_v1 { "CancelTask" } else { "tasks/cancel" },
        "params": {"id": task_id},
    });
    let (_, raw) = post_jsonrpc(client, peer, &payload, false).await?;
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("A2A peer '{}' returned invalid JSON", peer.config.name))?;
    if let Some(err) = parsed.get("error") {
        let msg = err["message"].as_str().unwrap_or("A2A CancelTask error");
        return Err(msg.to_string());
    }
    Ok(parsed["result"].clone())
}

async fn record_outbound_trace_and_audit(
    root: Option<&Path>,
    peer_name: &str,
    bridged_tool: &str,
    args: &Value,
    policy_verdict: &'static str,
    latency_ms: u64,
    outcome: &Result<Value, String>,
) {
    let Some(root) = root else {
        return;
    };
    let trace_root = root.to_path_buf();
    let audit_root = root.to_path_buf();
    let peer = peer_name.to_string();
    let tool = bridged_tool.to_string();
    let args_clone = args.clone();
    let (status_str, out_val, err_str, err_type) = match outcome {
        Ok(val) => ("completed", val.clone(), String::new(), None),
        Err(err) => ("failed", Value::Null, err.clone(), Some("upstream_failure")),
    };
    let can_audit = crate::may_write_native_store("tool_audit_store");
    let ts = now_utc_iso();
    let _ = tokio::task::spawn_blocking(move || {
        crate::trace_writer::record_complete_trace(
            &trace_root,
            crate::trace_writer::TraceRecordInput {
                kind: "a2a_outbound",
                title: &format!("a2a_peer:{peer}"),
                status: status_str,
                duration_ms: latency_ms as i64,
                metadata: &json!({"peer": peer, "bridgedTool": tool}),
                span_name: &format!("a2a.peer.{peer}"),
                span_kind: "a2a_peer_call",
                input: &args_clone,
                output: &out_val,
                error: &err_str,
            },
        );
        if can_audit {
            let args_hash = normalized_args_hash(Some(&args_clone));
            let entry = build_external_audit_entry(
                "a2a_external",
                &peer,
                "delegate",
                &tool,
                &args_hash,
                policy_verdict,
                "medium",
                latency_ms,
                err_type,
                "a2a",
                "outbound",
                &ts,
            );
            ToolAuditPaths::under(audit_root).sink().write(&entry);
        }
    })
    .await;
}

async fn api_list_peers() -> Response {
    let peers = refresh_peers(true).await;
    let items: Vec<Value> = peers
        .into_iter()
        .map(|(peer, open_secs)| {
            let skills = peer
                .card
                .as_ref()
                .and_then(|c| c.get("skills"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            json!({
                "name": peer.config.name,
                "bridgedTool": peer.config.bridged_tool,
                "url": peer.config.url,
                "rpcUrl": peer.rpc_url,
                "protocolVersion": peer.negotiated_version,
                "streaming": peer.streaming,
                "available": peer.available,
                "status": if open_secs > 0.0 {
                    "circuit_open"
                } else if peer.available {
                    "ok"
                } else {
                    "unavailable"
                },
                "skills": skills,
                "card": peer.card,
                "lastError": peer.last_error,
                "lastLatencyMs": peer.last_latency_ms,
                "lastRefreshAt": peer.last_refresh_at,
                "circuitOpenSeconds": open_secs,
            })
        })
        .collect();
    Json(json!({"ok": true, "peers": items})).into_response()
}

async fn api_delegate_peer(
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let (peer, circuit_open) = match resolve_peer(&peer_name).await {
        Ok(found) => found,
        Err(message) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "code": "not_found", "error": message})),
            )
                .into_response();
        }
    };
    if circuit_open {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "code": "circuit_open",
                "error": format!("A2A peer '{}' circuit breaker is open", peer.config.name),
            })),
        )
            .into_response();
    }
    let text = body
        .get("text")
        .or_else(|| body.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let data = body
        .get("data")
        .filter(|v| v.is_object() || v.is_array())
        .cloned();
    if text.trim().is_empty() && data.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "code": "invalid_payload", "error": "text or data is required"})),
        )
            .into_response();
    }
    let req = DelegateRequest {
        text,
        context_id: body
            .get("contextId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        data,
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
    };
    let started = Instant::now();
    let outcome = delegate_to_peer(&peer, &req).await;
    let latency_ms = started.elapsed().as_millis() as u64;
    record_peer_outcome(&peer.config.safe_name, outcome.is_ok());
    let root = crate::data_routes::workspace_root();
    record_outbound_trace_and_audit(
        Some(&root),
        &peer.config.name,
        &peer.config.bridged_tool,
        &body,
        "allow",
        latency_ms,
        &outcome,
    )
    .await;
    match outcome {
        Ok(result) => Json(result).into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "code": "upstream_failure", "error": error})),
        )
            .into_response(),
    }
}

async fn api_get_peer_task(AxumPath((peer_name, task_id)): AxumPath<(String, String)>) -> Response {
    let (peer, _) = match resolve_peer(&peer_name).await {
        Ok(found) => found,
        Err(message) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "code": "not_found", "error": message})),
            )
                .into_response();
        }
    };
    let client = match build_http_client(&peer.config) {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "code": "upstream_failure", "error": err})),
            )
                .into_response();
        }
    };
    match get_peer_task_with_client(&client, &peer, &task_id).await {
        Ok(task) => {
            Json(json!({"ok": true, "peer": peer.config.name, "task": task})).into_response()
        }
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "code": "upstream_failure", "error": error})),
        )
            .into_response(),
    }
}

async fn api_cancel_peer_task(
    AxumPath((peer_name, task_id)): AxumPath<(String, String)>,
) -> Response {
    let (peer, _) = match resolve_peer(&peer_name).await {
        Ok(found) => found,
        Err(message) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "code": "not_found", "error": message})),
            )
                .into_response();
        }
    };
    let client = match build_http_client(&peer.config) {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "code": "upstream_failure", "error": err})),
            )
                .into_response();
        }
    };
    match cancel_peer_task_with_client(&client, &peer, &task_id).await {
        Ok(task) => {
            Json(json!({"ok": true, "peer": peer.config.name, "task": task})).into_response()
        }
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "code": "upstream_failure", "error": error})),
        )
            .into_response(),
    }
}

/// Expose configured external A2A peers as MCP/chat tools (`a2a__<peer>`).
pub(crate) async fn a2a_tool_definitions() -> Vec<Value> {
    let env_key = PeerEnvKey::from_env();
    if !env_key.enabled || env_key.peers_raw.trim().is_empty() {
        return Vec::new();
    }
    let peers = refresh_peers(false).await;
    peers
        .into_iter()
        .map(|(peer, _)| {
            let description = peer
                .card
                .as_ref()
                .and_then(|c| c.get("description").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(|desc| format!("Delegate a task to external A2A peer '{}': {desc}", peer.config.name))
                .unwrap_or_else(|| format!("Delegate a task to external A2A peer '{}'", peer.config.name));
            json!({
                "name": peer.config.bridged_tool,
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "text": {"type": "string", "description": "Prompt or instruction to send to the remote A2A agent"},
                        "contextId": {"type": "string", "description": "Optional conversation contextId for multi-turn continuity"},
                        "data": {"type": "object", "description": "Optional structured JSON payload for A2A v1.0 data parts"},
                        "stream": {"type": "boolean", "description": "Use SSE streaming when supported by the peer", "default": false},
                    },
                    "required": ["text"],
                },
                "annotations": {
                    "readOnlyHint": false,
                    "openWorldHint": true,
                    "idempotentHint": false,
                },
            })
        })
        .collect()
}

/// Execute an `a2a__<peer>` tool call inside `ToolRoundExecutor` or `/mcp`, gated by `ToolPolicy`.
pub(crate) async fn execute_bridged_peer_tool(
    tool_name: &str,
    arguments: &Value,
    policy: Option<&Mutex<ToolPolicy>>,
    root: Option<&Path>,
) -> Value {
    let Some(policy) = policy else {
        return json!({
            "ok": false,
            "tool": tool_name,
            "error": "External A2A peer tools require ToolPolicy",
            "code": "forbidden",
        });
    };
    let (peer, circuit_open) = match resolve_peer(tool_name).await {
        Ok(found) => found,
        Err(message) => {
            return json!({
                "ok": false,
                "tool": tool_name,
                "error": message,
                "code": "upstream_failure",
            });
        }
    };
    let decision = {
        let mut guard = policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.register_external_tool(
            peer.config.bridged_tool.clone(),
            "medium",
            true,
            false,
            false,
            false,
        );
        guard.evaluate(tool_name, Some(arguments), None)
    };
    if !decision.allowed() {
        return ToolPolicy::denial_output(&decision);
    }
    if circuit_open {
        return json!({
            "ok": false,
            "tool": tool_name,
            "error": format!("External A2A peer '{}' circuit breaker is open", peer.config.name),
            "code": "upstream_failure",
        });
    }
    let text = arguments
        .get("text")
        .or_else(|| arguments.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let data = arguments
        .get("data")
        .filter(|v| v.is_object() || v.is_array())
        .cloned();
    if text.trim().is_empty() && data.is_none() {
        return json!({
            "ok": false,
            "tool": tool_name,
            "error": "text or data is required",
            "code": "invalid_payload",
        });
    }
    let req = DelegateRequest {
        text,
        context_id: arguments
            .get("contextId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        data,
        stream: arguments
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let started = Instant::now();
    let outcome = delegate_to_peer(&peer, &req).await;
    let latency_ms = started.elapsed().as_millis() as u64;
    record_peer_outcome(&peer.config.safe_name, outcome.is_ok());
    record_outbound_trace_and_audit(
        root,
        &peer.config.name,
        &peer.config.bridged_tool,
        arguments,
        decision.policy_verdict(),
        latency_ms,
        &outcome,
    )
    .await;
    let raw_output = match outcome {
        Ok(result) => json!({
            "ok": result["ok"].as_bool().unwrap_or(true),
            "tool": tool_name,
            "result": result,
        }),
        Err(error) => json!({
            "ok": false,
            "tool": tool_name,
            "error": error,
            "code": "upstream_failure",
        }),
    };
    let mut guard = policy
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.sanitize_result(tool_name, raw_output)
}

/// Read-only summary of configured external A2A peers for `/api/mcp/interop`.
pub(crate) fn peers_status_summary() -> Value {
    let env_key = PeerEnvKey::from_env();
    let configured = parse_configured_peers(&env_key);
    let peer_names: Vec<String> = configured.iter().map(|p| p.name.clone()).collect();
    let bridged_tools: Vec<String> = configured.iter().map(|p| p.bridged_tool.clone()).collect();
    json!({
        "enabled": env_key.enabled,
        "peerCount": configured.len(),
        "peers": peer_names,
        "bridgedTools": bridged_tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_allows_https_and_loopback_but_blocks_remote_http_and_userinfo() {
        assert!(validate_peer_url("https://agent.example.com/a2a", false).is_ok());
        assert!(validate_peer_url("http://127.0.0.1:9001", false).is_ok());
        assert!(validate_peer_url("http://localhost:8080/a2a", false).is_ok());
        assert!(validate_peer_url("http://agent.example.com/a2a", false).is_err());
        assert!(validate_peer_url("http://agent.example.com/a2a", true).is_ok());
        assert!(validate_peer_url("https://user:pass@agent.example.com/a2a", true).is_err());
        assert!(validate_peer_url("ftp://127.0.0.1/a2a", true).is_err());
    }

    #[test]
    fn parse_sse_frames_extracts_multiple_jsonrpc_events() {
        let raw = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"task\":{\"id\":\"t1\"}}}\n\n\
                   event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"statusUpdate\":{\"status\":{\"state\":\"TASK_STATE_COMPLETED\"}}}}\n\n";
        let frames = parse_sse_frames(raw);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["result"]["task"]["id"], "t1");
        assert_eq!(
            frames[1]["result"]["statusUpdate"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
    }
}

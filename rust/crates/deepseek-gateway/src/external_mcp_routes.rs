//! `GET /api/mcp/external/tools`.
//!
//! Mirrors `_list_external_mcp_tools()` / `ExternalMCPToolRegistry`: when
//! `MCP_CLIENT_ENABLED` is false or no outbound servers are configured, answers
//! quickly without making network requests. When enabled with `MCP_CLIENT_SERVERS`,
//! connects via Streamable HTTP JSON-RPC (`initialize` -> `tools/list`, JSON or
//! SSE `data:` payloads), infers conservative risk/capability profiles, and
//! emits collision-safe `mcp__<server>__<tool>` descriptors.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::Method;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::python_json::value_str;
use deepseek_policy::tool_policy::{
    AuditSink, ToolAuditPaths, ToolPolicy, build_external_audit_entry, normalized_args_hash,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::backup_catalog_routes::utc_iso_from_unix;
use crate::mcp_status_routes::{
    env_bool, env_float_clamped, env_int_clamped, parse_client_servers,
};
use crate::route_support;

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const REGISTRY_TTL_SECONDS: u64 = 60;

const URL_KEYS: [&str; 6] = ["url", "uri", "endpoint", "base_url", "host", "domain"];
const PATH_KEYS: [&str; 7] = [
    "path",
    "file",
    "filename",
    "filepath",
    "directory",
    "folder",
    "dir",
];
const SENSITIVE_KEYS: [&str; 9] = [
    "env",
    "token",
    "secret",
    "key",
    "password",
    "apikey",
    "api_key",
    "credential",
    "auth",
];
const DESTRUCTIVE_WORDS: [&str; 6] = [
    "delete",
    "remove",
    "destroy",
    "drop",
    "truncate",
    "overwrite",
];

#[derive(Clone)]
struct ServerConfig {
    name: String,
    url: String,
    timeout_seconds: i64,
    protected_stateless: bool,
}

struct RpcFailure {
    message: String,
    error_type: &'static str,
    retry_count: usize,
    latency_ms: u64,
    timed_out: bool,
}

struct RpcSuccess {
    body: Value,
    session_id: Option<String>,
    retry_count: usize,
    latency_ms: u64,
}

#[derive(Clone)]
struct ToolProfile {
    server: String,
    tool: String,
    bridged_name: String,
    risk: &'static str,
    network: bool,
    filesystem: bool,
    requires_approval: bool,
    sensitive_sink: bool,
    input_schema: Value,
}

#[derive(Clone)]
struct CachedToolEntry {
    server: ServerConfig,
    profile: ToolProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegistryEnvKey {
    enabled: bool,
    servers_raw: String,
    timeouts_raw: String,
    stateless_url: String,
    stateless_token_configured: bool,
    default_timeout: i64,
    max_retries: i64,
    retry_backoff_milli: u64,
    cb_failures: i64,
    cb_reset_secs: i64,
}

impl RegistryEnvKey {
    fn from_env() -> Self {
        let default_timeout = env_int_clamped("MCP_CLIENT_TIMEOUT_SECONDS", 30, 1, 600);
        let max_retries = env_int_clamped("MCP_CLIENT_MAX_RETRIES", 1, 0, 5);
        let retry_backoff = env_float_clamped("MCP_CLIENT_RETRY_BACKOFF_SECONDS", 0.25, 0.0, 10.0);
        let cb_failures = env_int_clamped("MCP_CLIENT_CIRCUIT_BREAKER_FAILURES", 3, 1, 20);
        let cb_reset_secs =
            env_int_clamped("MCP_CLIENT_CIRCUIT_BREAKER_RESET_SECONDS", 60, 1, 3600);
        Self {
            enabled: env_bool("MCP_CLIENT_ENABLED", false),
            servers_raw: std::env::var("MCP_CLIENT_SERVERS").unwrap_or_default(),
            timeouts_raw: std::env::var("MCP_CLIENT_SERVER_TIMEOUTS").unwrap_or_default(),
            stateless_url: std::env::var("MCP_STATELESS_SERVICE_URL").unwrap_or_default(),
            stateless_token_configured: stateless_token().is_some(),
            default_timeout,
            max_retries,
            retry_backoff_milli: (retry_backoff * 1000.0).round() as u64,
            cb_failures,
            cb_reset_secs,
        }
    }
}

#[derive(Clone, Default)]
struct CircuitState {
    consecutive_failures: i64,
    circuit_open_until: Option<Instant>,
}

struct RegistryCache {
    env_key: RegistryEnvKey,
    refreshed_at: Option<Instant>,
    entries: HashMap<String, CachedToolEntry>,
    circuits: HashMap<(String, String), CircuitState>,
}

static REGISTRY_CACHE: OnceLock<Mutex<Option<RegistryCache>>> = OnceLock::new();

pub(crate) fn parse_bridged_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.trim().strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

pub fn router() -> Router {
    Router::new().route("/api/mcp/external/tools", any(dispatch))
}

async fn dispatch(method: Method) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return route_support::unallowed_api_method(method, Method::GET);
    }
    let body = build_external_tools_body().await;
    if method == Method::HEAD {
        axum::http::StatusCode::OK.into_response()
    } else {
        Json(body).into_response()
    }
}

fn stateless_token() -> Option<String> {
    std::env::var("MCP_STATELESS_SERVICE_TOKEN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn stateless_server(timeout_seconds: i64) -> Option<ServerConfig> {
    let mut url =
        reqwest::Url::parse(std::env::var("MCP_STATELESS_SERVICE_URL").ok()?.trim()).ok()?;
    if url.path() != "/mcp"
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.scheme() != "https" {
        url.set_path("/");
        url = crate::native_llama::loopback_origin(url.as_str())?;
        url.set_path("/mcp");
    }
    stateless_token()?;
    Some(ServerConfig {
        name: "stateless".to_owned(),
        url: url.to_string(),
        timeout_seconds,
        protected_stateless: true,
    })
}

fn configured_server_list() -> (bool, Vec<ServerConfig>, i64, f64, i64) {
    let enabled = env_bool("MCP_CLIENT_ENABLED", false);
    let default_timeout = env_int_clamped("MCP_CLIENT_TIMEOUT_SECONDS", 30, 1, 600);
    let max_retries = env_int_clamped("MCP_CLIENT_MAX_RETRIES", 1, 0, 5);
    let retry_backoff = env_float_clamped("MCP_CLIENT_RETRY_BACKOFF_SECONDS", 0.25, 0.0, 10.0);
    let cb_failures = env_int_clamped("MCP_CLIENT_CIRCUIT_BREAKER_FAILURES", 3, 1, 20);
    let (servers, timeouts) = parse_client_servers();
    let mut list: Vec<_> = servers
        .into_iter()
        .map(|(name, url)| {
            let trimmed_url = url.trim_end_matches('/').to_string();
            let timeout = timeouts.get(&name).copied().unwrap_or(default_timeout);
            ServerConfig {
                name,
                url: trimmed_url,
                timeout_seconds: timeout,
                protected_stateless: false,
            }
        })
        .collect();
    let stateless = stateless_server(default_timeout);
    let active = enabled || stateless.is_some();
    if let Some(server) = stateless {
        if !enabled {
            list.clear();
        }
        list.retain(|existing| existing.name != server.name);
        list.push(server);
    }
    (active, list, max_retries, retry_backoff, cb_failures)
}

pub(crate) async fn build_external_tools_body() -> Value {
    let env_key = RegistryEnvKey::from_env();
    let (enabled, servers, max_retries, retry_backoff, cb_failures) = configured_server_list();
    if !enabled || servers.is_empty() {
        store_registry_snapshot(env_key, HashMap::new(), Vec::new());
        let server_statuses: Vec<Value> = servers
            .iter()
            .map(|server| {
                json!({
                    "name": server.name,
                    "url": server.url,
                    "available": false,
                    "status": "unknown",
                    "timeoutSeconds": server.timeout_seconds,
                    "consecutiveFailures": 0,
                    "failureCount": 0,
                    "timeoutCount": 0,
                    "callCount": 0,
                    "lastError": "",
                    "lastErrorType": "",
                    "lastRefreshAt": "",
                    "lastSuccessAt": "",
                    "lastCallAt": "",
                    "lastLatencyMs": 0,
                    "lastRetryCount": 0,
                    "circuitOpenSeconds": 0.0,
                })
            })
            .collect();
        return json!({
            "ok": true,
            "servers": server_statuses,
            "tools": [],
        });
    }

    let mut server_statuses = Vec::with_capacity(servers.len());
    let mut existing_names = HashSet::new();
    let mut tools_out = Vec::new();
    let mut cached_entries = HashMap::new();
    let mut circuit_updates = Vec::with_capacity(servers.len());

    for server in &servers {
        let (health_json, fetched_tools) =
            fetch_server_tools(server, max_retries, retry_backoff, cb_failures).await;
        let server_ok = health_json.get("available").and_then(Value::as_bool) == Some(true);
        circuit_updates.push(((server.name.clone(), server.url.clone()), server_ok));
        server_statuses.push(health_json);
        for tool_def in fetched_tools {
            if !tool_def.is_object() {
                continue;
            }
            let profile = infer_profile(&server.name, &tool_def);
            if server.protected_stateless && stateless_description(&profile.tool).is_none() {
                continue;
            }
            let profile = collision_safe_profile(profile, &mut existing_names);
            tools_out.push(json!({
                "server": profile.server,
                "tool": profile.tool,
                "bridgedName": profile.bridged_name,
                "risk": profile.risk,
                "network": profile.network,
                "filesystem": profile.filesystem,
                "requiresApproval": profile.requires_approval,
            }));
            cached_entries.insert(
                profile.bridged_name.clone(),
                CachedToolEntry {
                    server: server.clone(),
                    profile,
                },
            );
        }
    }
    store_registry_snapshot(env_key, cached_entries, circuit_updates);

    json!({
        "ok": true,
        "servers": server_statuses,
        "tools": tools_out,
    })
}

fn store_registry_snapshot(
    env_key: RegistryEnvKey,
    entries: HashMap<String, CachedToolEntry>,
    circuit_updates: Vec<((String, String), bool)>,
) {
    let cb_failures = env_key.cb_failures;
    let cb_reset_secs = env_key.cb_reset_secs.max(1) as u64;
    let cell = REGISTRY_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut circuits = match guard.take() {
        Some(prev) if prev.env_key == env_key => prev.circuits,
        _ => HashMap::new(),
    };
    for (server_key, ok) in circuit_updates {
        let state = circuits.entry(server_key).or_default();
        if ok {
            state.consecutive_failures = 0;
            state.circuit_open_until = None;
        } else {
            state.consecutive_failures += 1;
            if state.consecutive_failures >= cb_failures {
                state.circuit_open_until =
                    Some(Instant::now() + Duration::from_secs(cb_reset_secs));
            }
        }
    }
    *guard = Some(RegistryCache {
        env_key,
        refreshed_at: Some(Instant::now()),
        entries,
        circuits,
    });
}

fn now_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    utc_iso_from_unix(secs)
}

async fn open_server_session(
    client: &reqwest::Client,
    server: &ServerConfig,
    max_retries: i64,
    retry_backoff: f64,
) -> Result<(String, String), RpcFailure> {
    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "deepseek-infra-client",
                "version": "1.0",
            },
        },
    });
    let init_resp = rpc_call(
        client,
        server,
        &init_payload,
        "",
        "",
        max_retries,
        retry_backoff,
    )
    .await?;
    if server.protected_stateless
        && init_resp.body["result"]["serverInfo"]["name"] != "deepseek-infra-stateless-mcp"
    {
        return Err(RpcFailure {
            message: "The configured service did not identify as the stateless MCP task plane"
                .into(),
            error_type: "invalid_response",
            retry_count: 0,
            latency_ms: init_resp.latency_ms,
            timed_out: false,
        });
    }

    let session_id = init_resp.session_id.unwrap_or_default();
    let protocol_version = init_resp
        .body
        .get("result")
        .and_then(|result| result.get("protocolVersion"))
        .filter(|value| python_truthy(value))
        .map(value_str)
        .unwrap_or_default();

    let notify_payload = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    });
    let _ = post_once(
        client,
        &server.url,
        &notify_payload,
        &protocol_version,
        &session_id,
    )
    .await;
    Ok((protocol_version, session_id))
}

fn server_client(server: &ServerConfig) -> Result<reqwest::Client, String> {
    let timeout = Duration::from_secs(server.timeout_seconds.max(1) as u64);
    let mut builder = reqwest::Client::builder().timeout(timeout);
    if server.protected_stateless {
        use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
        let token = stateless_token().ok_or("Missing stateless MCP service credential")?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "Invalid stateless MCP service credential")?;
        authorization.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, authorization);
        builder = builder
            .default_headers(headers)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
    }
    builder.build().map_err(|error| error.to_string())
}

async fn fetch_server_tools(
    server: &ServerConfig,
    max_retries: i64,
    retry_backoff: f64,
    cb_failures: i64,
) -> (Value, Vec<Value>) {
    let client = match server_client(server) {
        Ok(client) => client,
        Err(error) => {
            return (
                failure_health_json(
                    server,
                    &RpcFailure {
                        message: format!("MCP server {} is unreachable: {error}", server.name),
                        error_type: "unreachable",
                        retry_count: 0,
                        latency_ms: 0,
                        timed_out: false,
                    },
                    cb_failures,
                ),
                Vec::new(),
            );
        }
    };

    let (protocol_version, session_id) =
        match open_server_session(&client, server, max_retries, retry_backoff).await {
            Ok(session) => session,
            Err(failure) => {
                return (
                    failure_health_json(server, &failure, cb_failures),
                    Vec::new(),
                );
            }
        };

    let list_payload = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
    });
    let list_resp = match rpc_call(
        &client,
        server,
        &list_payload,
        &protocol_version,
        &session_id,
        max_retries,
        retry_backoff,
    )
    .await
    {
        Ok(ok) => ok,
        Err(failure) => {
            return (
                failure_health_json(server, &failure, cb_failures),
                Vec::new(),
            );
        }
    };

    let tools = list_resp
        .body
        .get("result")
        .and_then(|result| result.get("tools"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ts = now_utc_iso();
    let health = json!({
        "name": server.name,
        "url": server.url,
        "available": true,
        "status": "ok",
        "timeoutSeconds": server.timeout_seconds,
        "consecutiveFailures": 0,
        "failureCount": 0,
        "timeoutCount": 0,
        "callCount": 0,
        "lastError": "",
        "lastErrorType": "",
        "lastRefreshAt": ts,
        "lastSuccessAt": ts,
        "lastCallAt": "",
        "lastLatencyMs": list_resp.latency_ms,
        "lastRetryCount": list_resp.retry_count,
        "circuitOpenSeconds": 0.0,
    });
    (health, tools)
}

fn failure_health_json(server: &ServerConfig, failure: &RpcFailure, cb_failures: i64) -> Value {
    let ts = now_utc_iso();
    let open = cb_failures <= 1;
    let reset_seconds = env_int_clamped("MCP_CLIENT_CIRCUIT_BREAKER_RESET_SECONDS", 60, 1, 3600);
    json!({
        "name": server.name,
        "url": server.url,
        "available": false,
        "status": if open { "circuit_open" } else { "unavailable" },
        "timeoutSeconds": server.timeout_seconds,
        "consecutiveFailures": 1,
        "failureCount": 1,
        "timeoutCount": if failure.timed_out { 1 } else { 0 },
        "callCount": 0,
        "lastError": failure.message,
        "lastErrorType": failure.error_type,
        "lastRefreshAt": ts,
        "lastSuccessAt": "",
        "lastCallAt": "",
        "lastLatencyMs": failure.latency_ms,
        "lastRetryCount": failure.retry_count,
        "circuitOpenSeconds": if open { reset_seconds as f64 } else { 0.0 },
    })
}

async fn rpc_call(
    client: &reqwest::Client,
    server: &ServerConfig,
    payload: &Value,
    protocol_version: &str,
    session_id: &str,
    max_retries: i64,
    retry_backoff: f64,
) -> Result<RpcSuccess, RpcFailure> {
    let started = Instant::now();
    let max_attempts = (max_retries.max(0) + 1) as usize;
    let mut attempt = 1usize;
    loop {
        match post_once(client, &server.url, payload, protocol_version, session_id).await {
            Ok((status, resp_headers, raw)) => {
                if status >= 500 && attempt < max_attempts {
                    let delay = retry_backoff * (attempt as f64);
                    if delay > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    }
                    attempt += 1;
                    continue;
                }
                let latency_ms = started.elapsed().as_millis() as u64;
                let retry_count = attempt.saturating_sub(1);
                if status >= 400 {
                    return Err(RpcFailure {
                        message: format!("MCP server {} returned HTTP {status}", server.name),
                        error_type: "http_error",
                        retry_count,
                        latency_ms,
                        timed_out: false,
                    });
                }
                let parsed =
                    parse_rpc_body(&server.name, &resp_headers, &raw, retry_count, latency_ms)?;
                if let Some(error_obj) = parsed.get("error").and_then(Value::as_object) {
                    let code_str = error_obj
                        .get("code")
                        .map(value_str)
                        .unwrap_or_else(|| "None".to_string());
                    let msg_str = error_obj.get("message").map(value_str).unwrap_or_default();
                    return Err(RpcFailure {
                        message: format!(
                            "MCP server {} error {}: {}",
                            server.name, code_str, msg_str
                        ),
                        error_type: "upstream_failure",
                        retry_count,
                        latency_ms,
                        timed_out: false,
                    });
                }
                return Ok(RpcSuccess {
                    body: parsed,
                    session_id: resp_headers.get("mcp-session-id").cloned(),
                    retry_count,
                    latency_ms,
                });
            }
            Err(error) => {
                let is_timeout = error.is_timeout();
                if attempt < max_attempts {
                    let delay = retry_backoff * (attempt as f64);
                    if delay > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    }
                    attempt += 1;
                    continue;
                }
                return Err(RpcFailure {
                    message: format!("MCP server {} is unreachable: {error}", server.name),
                    error_type: if is_timeout { "timeout" } else { "unreachable" },
                    retry_count: attempt.saturating_sub(1),
                    latency_ms: started.elapsed().as_millis() as u64,
                    timed_out: is_timeout,
                });
            }
        }
    }
}

async fn post_once(
    client: &reqwest::Client,
    url: &str,
    payload: &Value,
    protocol_version: &str,
    session_id: &str,
) -> Result<(u16, HashMap<String, String>, Vec<u8>), reqwest::Error> {
    let encoded = serde_json::to_vec(payload).unwrap_or_default();
    let mut builder = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(encoded);
    if !protocol_version.is_empty() {
        builder = builder.header("MCP-Protocol-Version", protocol_version);
    }
    if !session_id.is_empty() {
        builder = builder.header("Mcp-Session-Id", session_id);
    }
    let response = builder.send().await?;
    let status = response.status().as_u16();
    let mut headers = HashMap::new();
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_ascii_lowercase(), text.to_string());
        }
    }
    let bytes = response.bytes().await?.to_vec();
    Ok((status, headers, bytes))
}

fn parse_rpc_body(
    server_name: &str,
    headers: &HashMap<String, String>,
    raw: &[u8],
    retry_count: usize,
    latency_ms: u64,
) -> Result<Value, RpcFailure> {
    if raw.is_empty() {
        return Err(RpcFailure {
            message: format!("MCP server {server_name} returned no response"),
            error_type: "upstream_failure",
            retry_count,
            latency_ms,
            timed_out: false,
        });
    }
    let text = std::str::from_utf8(raw).map_err(|_| RpcFailure {
        message: format!("MCP server {server_name} returned invalid JSON"),
        error_type: "schema_error",
        retry_count,
        latency_ms,
        timed_out: false,
    })?;
    let content_type = headers
        .get("content-type")
        .map(|value| value.as_str())
        .unwrap_or("");
    let parsed_opt = if content_type.contains("text/event-stream") {
        parse_sse_jsonrpc(text)
    } else {
        serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
    };
    match parsed_opt {
        Some(obj) => Ok(obj),
        None => Err(RpcFailure {
            message: format!("MCP server {server_name} returned invalid JSON"),
            error_type: "schema_error",
            retry_count,
            latency_ms,
            timed_out: false,
        }),
    }
}

fn parse_sse_jsonrpc(text: &str) -> Option<Value> {
    let normalized = text.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let mut data_parts = Vec::new();
        for line in block.split('\n') {
            if let Some(rest) = line.strip_prefix("data:") {
                data_parts.push(rest.trim_start());
            }
        }
        if data_parts.is_empty() {
            continue;
        }
        let joined = data_parts.join("");
        if let Ok(parsed) = serde_json::from_str::<Value>(&joined) {
            if parsed.is_object() {
                return Some(parsed);
            }
        }
    }
    None
}

fn safe_name(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn bridged_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", safe_name(server), safe_name(tool))
}

fn collect_schema_keys(schema: &Value) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return keys;
    };
    for (key, value) in properties {
        keys.insert(key.to_ascii_lowercase());
        if let Some(nested) = value.get("properties").and_then(Value::as_object) {
            for nested_key in nested.keys() {
                keys.insert(nested_key.to_ascii_lowercase());
            }
        }
    }
    keys
}

fn infer_profile(server_name: &str, tool_def: &Value) -> ToolProfile {
    let annotations = tool_def
        .get("annotations")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let schema = tool_def
        .get("inputSchema")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let description = tool_def
        .get("description")
        .filter(|value| python_truthy(value))
        .map(value_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let original_name = tool_def
        .get("name")
        .filter(|value| python_truthy(value))
        .map(value_str)
        .unwrap_or_default();

    let destructive = annotations
        .get("destructiveHint")
        .is_some_and(python_truthy);
    let open_world = annotations.get("openWorldHint").is_some_and(python_truthy);

    let schema_keys = collect_schema_keys(&schema);
    let has_url_key = URL_KEYS.iter().any(|key| schema_keys.contains(*key));
    let has_path_key = PATH_KEYS.iter().any(|key| schema_keys.contains(*key));
    let has_sensitive_key = SENSITIVE_KEYS.iter().any(|key| schema_keys.contains(*key));
    let has_destructive_desc = DESTRUCTIVE_WORDS
        .iter()
        .any(|word| description.contains(word));

    let mut risk = "medium";
    if destructive || has_sensitive_key || has_destructive_desc {
        risk = "high";
    }
    if has_url_key && has_sensitive_key {
        risk = "critical";
    }
    if (description.contains("critical") || description.contains("sensitive")) && risk == "medium" {
        risk = "high";
    }

    let network = open_world || has_url_key;
    let filesystem = has_path_key;
    let requires_approval =
        destructive || has_sensitive_key || risk == "high" || risk == "critical";

    ToolProfile {
        server: server_name.to_string(),
        tool: original_name.clone(),
        bridged_name: bridged_name(server_name, &original_name),
        risk,
        network,
        filesystem,
        requires_approval,
        sensitive_sink: has_sensitive_key,
        input_schema: schema,
    }
}

fn collision_safe_profile(mut profile: ToolProfile, existing: &mut HashSet<String>) -> ToolProfile {
    if !existing.contains(&profile.bridged_name) {
        existing.insert(profile.bridged_name.clone());
        return profile;
    }
    let mut hasher = Sha256::new();
    hasher.update(profile.server.as_bytes());
    hasher.update(b"\0");
    hasher.update(profile.tool.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    let suffix = &digest[..6];
    let mut candidate = format!("{}__{suffix}", profile.bridged_name);
    let mut counter = 2usize;
    while existing.contains(&candidate) {
        candidate = format!("{}__{suffix}{counter}", profile.bridged_name);
        counter += 1;
    }
    existing.insert(candidate.clone());
    profile.bridged_name = candidate;
    profile
}

async fn refresh_registry() {
    let env_key = RegistryEnvKey::from_env();
    let needs_refresh = {
        let cell = REGISTRY_CACHE.get_or_init(|| Mutex::new(None));
        let guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(cache) if cache.env_key == env_key => cache
                .refreshed_at
                .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(REGISTRY_TTL_SECONDS)),
            _ => true,
        }
    };
    if needs_refresh {
        let _ = build_external_tools_body().await;
    }
}

fn stateless_description(name: &str) -> Option<&'static str> {
    match name {
        "server_info" => Some("Inspect the stateless MCP task service"),
        "code_search" => Some("Search literal text in the task service workspace"),
        "start_test_run" => Some("Queue a test run with an idempotency key"),
        "get_task" => Some("Read the durable status and result of a test run"),
        "query_logs" => Some("Read selected output lines from a test run"),
        _ => None,
    }
}

pub(crate) fn stateless_configured() -> bool {
    stateless_server(30).is_some()
}

pub(crate) fn stateless_service_status() -> Value {
    let server = stateless_server(30);
    let cached_tools: Vec<String> = REGISTRY_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().map(|cache| {
                let mut names: Vec<String> = cache
                    .entries
                    .values()
                    .filter(|entry| entry.server.protected_stateless)
                    .map(|entry| entry.profile.bridged_name.clone())
                    .collect();
                names.sort();
                names
            })
        })
        .unwrap_or_default();
    json!({
        "configured": server.is_some(),
        "url": server.as_ref().map(|s| s.url.as_str()),
        "resourceTemplates": if server.is_some() {
            json!(["stateless://tasks/{taskId}", "stateless://tasks/{taskId}/logs"])
        } else {
            json!([])
        },
        "cachedTools": cached_tools,
    })
}

pub(crate) fn is_bridged_tool_mutating(bridged_name: &str) -> bool {
    if let Some((_, tool)) = parse_bridged_name(bridged_name) {
        if bridged_name.starts_with("mcp__stateless__") {
            return matches!(tool, "start_test_run" | "run_guided_test");
        }
    }
    if let Ok(guard) = REGISTRY_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        if let Some(entry) = guard
            .as_ref()
            .and_then(|cache| cache.entries.get(bridged_name))
        {
            return entry.profile.requires_approval
                || matches!(entry.profile.risk, "high" | "critical");
        }
    }
    true
}

pub(crate) async fn bridged_tool_definitions() -> Vec<Value> {
    let (active, servers, _, _, _) = configured_server_list();
    if !active || servers.is_empty() {
        return Vec::new();
    }
    refresh_registry().await;
    let cache = REGISTRY_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(cache) = cache.as_ref() else {
        return Vec::new();
    };
    let mut tools: Vec<(String, Value)> = cache
        .entries
        .values()
        .filter_map(|entry| {
            let (description, read_only) = if entry.server.protected_stateless {
                (
                    stateless_description(&entry.profile.tool)?.to_string(),
                    entry.profile.tool != "start_test_run",
                )
            } else {
                (
                    format!(
                        "Bridged external MCP tool '{}' from server '{}'",
                        entry.profile.tool, entry.profile.server
                    ),
                    !entry.profile.requires_approval
                        && !matches!(entry.profile.risk, "high" | "critical"),
                )
            };
            Some((
                entry.profile.bridged_name.clone(),
                json!({
                    "name": entry.profile.bridged_name,
                    "description": description,
                    "inputSchema": entry.profile.input_schema,
                    "annotations": {
                        "readOnlyHint": read_only,
                        "destructiveHint": entry.profile.requires_approval,
                        "openWorldHint": entry.profile.network,
                        "idempotentHint": entry.server.protected_stateless,
                    },
                }),
            ))
        })
        .collect();
    tools.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    tools.into_iter().map(|(_, tool)| tool).collect()
}

async fn resolve_entry_and_circuit(bridged_name: &str) -> (Option<CachedToolEntry>, bool) {
    refresh_registry().await;
    let cell = REGISTRY_CACHE.get_or_init(|| Mutex::new(None));
    let guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(cache) = guard.as_ref() else {
        return (None, false);
    };
    let entry = cache.entries.get(bridged_name).cloned();
    let circuit_open = entry.as_ref().is_some_and(|item| {
        cache
            .circuits
            .get(&(item.server.name.clone(), item.server.url.clone()))
            .and_then(|state| state.circuit_open_until)
            .is_some_and(|until| Instant::now() < until)
    });
    (entry, circuit_open)
}

fn record_call_circuit_outcome(server: &ServerConfig, ok: bool) {
    let env_key = RegistryEnvKey::from_env();
    let cb_failures = env_key.cb_failures;
    let cb_reset_secs = env_key.cb_reset_secs.max(1) as u64;
    let cell = REGISTRY_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(cache) = guard.as_mut() else {
        return;
    };
    if cache.env_key != env_key {
        return;
    }
    let state = cache
        .circuits
        .entry((server.name.clone(), server.url.clone()))
        .or_default();
    if ok {
        state.consecutive_failures = 0;
        state.circuit_open_until = None;
    } else {
        state.consecutive_failures += 1;
        if state.consecutive_failures >= cb_failures {
            state.circuit_open_until = Some(Instant::now() + Duration::from_secs(cb_reset_secs));
        }
    }
}

struct ExternalAuditEntry<'a> {
    server: &'a str,
    tool: &'a str,
    bridged_tool: &'a str,
    arguments: &'a Value,
    policy_verdict: &'static str,
    risk: &'static str,
    latency_ms: u64,
    error_type: Option<&'static str>,
}

async fn write_external_audit_async(
    root: Option<&Path>,
    audit_enabled: bool,
    audit: ExternalAuditEntry<'_>,
) {
    let Some(root) = root else {
        return;
    };
    if !audit_enabled || !crate::may_write_native_store("tool_audit_store") {
        return;
    }
    let root = root.to_path_buf();
    let server = audit.server.to_string();
    let tool = audit.tool.to_string();
    let bridged_tool = audit.bridged_tool.to_string();
    let args_hash = normalized_args_hash(Some(audit.arguments));
    let policy_verdict = audit.policy_verdict;
    let risk = audit.risk;
    let latency_ms = audit.latency_ms;
    let error_type = audit.error_type;
    let ts = now_utc_iso();
    let _ = tokio::task::spawn_blocking(move || {
        let entry = build_external_audit_entry(
            "mcp_external",
            &server,
            &tool,
            &bridged_tool,
            &args_hash,
            policy_verdict,
            risk,
            latency_ms,
            error_type,
            "mcp",
            "outbound",
            &ts,
        );
        ToolAuditPaths::under(root).sink().write(&entry);
    })
    .await;
}

pub(crate) async fn execute_bridged_tool(
    bridged_name: &str,
    arguments: &Value,
    policy: Option<&Mutex<ToolPolicy>>,
    root: Option<&Path>,
) -> Value {
    let Some((server_name, original_fallback)) = parse_bridged_name(bridged_name) else {
        return json!({
            "ok": false,
            "tool": if bridged_name.is_empty() { "unknown" } else { bridged_name },
            "error": "Not a bridged external MCP tool",
            "code": "invalid_payload",
        });
    };
    let Some(policy) = policy else {
        return json!({
            "ok": false,
            "tool": bridged_name,
            "error": "External MCP tools require ToolPolicy",
            "code": "forbidden",
        });
    };

    let (entry, circuit_open) = resolve_entry_and_circuit(bridged_name).await;
    let (decision, audit_enabled) = {
        let mut guard = policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref item) = entry {
            guard.register_external_tool(
                item.profile.bridged_name.clone(),
                item.profile.risk,
                item.profile.network,
                item.profile.filesystem,
                item.profile.requires_approval,
                item.profile.sensitive_sink,
            );
        }
        let schema = entry.as_ref().map(|item| &item.profile.input_schema);
        let decision = guard.evaluate(bridged_name, Some(arguments), schema);
        let audit_enabled = guard.audit_enabled();
        (decision, audit_enabled)
    };
    if !decision.allowed() {
        if let Some(ref item) = entry {
            write_external_audit_async(
                root,
                audit_enabled,
                ExternalAuditEntry {
                    server: &item.profile.server,
                    tool: &item.profile.tool,
                    bridged_tool: bridged_name,
                    arguments,
                    policy_verdict: decision.policy_verdict(),
                    risk: item.profile.risk,
                    latency_ms: 0,
                    error_type: Some("policy_denied"),
                },
            )
            .await;
        }
        return ToolPolicy::denial_output(&decision);
    }

    let Some(item) = entry else {
        return json!({
            "ok": false,
            "tool": bridged_name,
            "error": format!("External MCP server '{server_name}' is unavailable"),
            "code": "upstream_failure",
        });
    };
    if circuit_open {
        return json!({
            "ok": false,
            "tool": bridged_name,
            "error": format!("External MCP server '{}' is unavailable", item.server.name),
            "code": "upstream_failure",
        });
    }

    let client = match server_client(&item.server) {
        Ok(client) => client,
        Err(error) => {
            return json!({
                "ok": false,
                "tool": bridged_name,
                "error": format!("MCP server {} is unreachable: {error}", item.server.name),
                "code": "upstream_failure",
            });
        }
    };

    let max_retries = env_int_clamped("MCP_CLIENT_MAX_RETRIES", 1, 0, 5);
    let retry_backoff = env_float_clamped("MCP_CLIENT_RETRY_BACKOFF_SECONDS", 0.25, 0.0, 10.0);
    let started = Instant::now();
    let call_outcome = async {
        let (protocol_version, session_id) =
            open_server_session(&client, &item.server, max_retries, retry_backoff).await?;
        let call_payload = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": item.profile.tool,
                "arguments": arguments,
            },
        });
        rpc_call(
            &client,
            &item.server,
            &call_payload,
            &protocol_version,
            &session_id,
            max_retries,
            retry_backoff,
        )
        .await
    }
    .await;

    let latency_ms = started.elapsed().as_millis() as u64;
    let tool_name = if item.profile.tool.is_empty() {
        original_fallback
    } else {
        item.profile.tool.as_str()
    };

    let rpc_success = match call_outcome {
        Ok(ok) => ok,
        Err(failure) => {
            record_call_circuit_outcome(&item.server, false);
            write_external_audit_async(
                root,
                audit_enabled,
                ExternalAuditEntry {
                    server: &item.server.name,
                    tool: tool_name,
                    bridged_tool: bridged_name,
                    arguments,
                    policy_verdict: decision.policy_verdict(),
                    risk: item.profile.risk,
                    latency_ms,
                    error_type: Some(failure.error_type),
                },
            )
            .await;
            return json!({
                "ok": false,
                "tool": bridged_name,
                "error": failure.message,
                "code": "upstream_failure",
            });
        }
    };

    record_call_circuit_outcome(&item.server, true);
    let result = rpc_success
        .body
        .get("result")
        .cloned()
        .unwrap_or(Value::Null);
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut output = json!({
        "ok": !is_error,
        "tool": bridged_name,
        "result": result,
    });
    if is_error {
        if let Some(fields) = output.as_object_mut() {
            fields.insert("code".to_string(), json!("upstream_tool_error"));
            fields.insert(
                "error".to_string(),
                json!("External MCP tool returned isError=true"),
            );
        }
    }
    let output = {
        let mut guard = policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sanitize_result(bridged_name, output)
    };
    let error_type = if is_error { Some("tool_error") } else { None };
    write_external_audit_async(
        root,
        audit_enabled,
        ExternalAuditEntry {
            server: &item.server.name,
            tool: tool_name,
            bridged_tool: bridged_name,
            arguments,
            policy_verdict: decision.policy_verdict(),
            risk: item.profile.risk,
            latency_ms,
            error_type,
        },
    )
    .await;
    output
}

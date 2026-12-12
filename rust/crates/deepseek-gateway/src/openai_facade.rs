//! The OpenAI facade's payload translation — `openai_to_internal_payload`.
//!
//! Mirrors `deepseek_infra/infra/gateway/openai_api.py:29`. `POST /v1/chat/completions`
//! is a *facade*: it accepts an OpenAI body, translates it into the internal chat
//! payload, and hands that to the provider — `resolve_provider(model).chat(payload)` →
//! `call_deepseek` → `prepare_deepseek_call` → `build_deepseek_request`, which is what
//! actually builds the upstream body. The translation is therefore part of the public
//! contract, and it is deliberately narrow.
//!
//! # What the translation forwards, and what it drops
//!
//! It forwards exactly: `model` (normalized through `MODEL_ALIASES`), `messages`
//! (verbatim and unvalidated — `build_deepseek_request` is what validates them),
//! `stream` (Python truthiness, so the string `"false"` is **true**), `thinkingEnabled:
//! false`, `localBaseUrl`, and `temperature` when it is a real number.
//!
//! Everything else an OpenAI client may send — `tools`, `tool_choice`, `max_tokens`,
//! `top_p`, `reasoning_effort`, `thinking` — is **dropped**, and that is the oracle's
//! behaviour rather than an omission: the facade's tools come from the internal catalog
//! (`tools_for_payload`) and reasoning is off by construction, so the standard endpoint
//! returns deterministic content only.
//!
//! # Why this module exists
//!
//! The native route built its upstream body straight from the OpenAI request
//! (`request_preparation::prepare_chat_request`), which **forwards** `tools`,
//! `tool_choice`, `max_tokens`, `top_p` and `reasoning_effort` — all of which the
//! oracle drops — and never sets `thinkingEnabled` or `localBaseUrl`. That is a visible
//! divergence on a public route, so this is the front half of the fix:
//! `examples/openai_facade_parity_probe.rs` pins every accept and refuse case against
//! the real Python function before the route is moved onto it.

use serde_json::{Map, Value};

use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::core_utils::{normalize_model_name, python_truthy};
use deepseek_policy::model_router::ModelRouterSettings;
use deepseek_policy::python_json::OrderedJson;

/// `settings.default_model` — the fallback when the body carries no truthy `model`.
pub const DEFAULT_MODEL: &str = "deepseek-v4-pro";

/// Mirrors `openai_to_internal_payload`.
///
/// `local_base_url` is `request_base_url(request)` at the route layer; it travels in the
/// payload because the internal path uses it for the local-provider arm.
///
/// The two refusals are `AppError(..., INVALID_PAYLOAD)`, 400 — the same shape the route
/// layer has always returned for a malformed body, so a client that only reads the
/// status code sees no change.
pub fn openai_to_internal_payload(
    body: &Value,
    local_base_url: &str,
    router: &ModelRouterSettings,
) -> Result<Value, AppError> {
    let Some(object) = body.as_object() else {
        return Err(invalid_payload("Request body must be a JSON object"));
    };
    let messages = match object.get("messages") {
        Some(Value::Array(turns)) if !turns.is_empty() => Value::Array(turns.clone()),
        _ => return Err(invalid_payload("messages must be a non-empty array")),
    };

    // `body.get("model") or settings.default_model`, then `normalize_model_name`. The
    // `or` is Python's: a falsy model (`""`, `null`, `0`, `false`, `[]`, `{}`) falls back
    // to the default, so `normalize_model_name` is never handed a falsy value.
    let model = match object.get("model") {
        Some(value) if python_truthy(value) => {
            normalize_model_name(Some(value), &router.model_aliases)
        }
        _ => normalize_model_name(
            Some(&Value::String(router.default_model.clone())),
            &router.model_aliases,
        ),
    };

    let mut payload = Map::new();
    payload.insert("model".to_string(), Value::String(model));
    payload.insert("messages".to_string(), messages);
    payload.insert(
        "stream".to_string(),
        Value::Bool(python_truthy(object.get("stream").unwrap_or(&Value::Null))),
    );
    // "Standard OpenAI endpoint: deterministic content only, no reasoning tokens."
    payload.insert("thinkingEnabled".to_string(), Value::Bool(false));
    if object.get("tool_choice").and_then(Value::as_str) == Some("none") {
        payload.insert("toolsEnabled".to_string(), Value::Bool(false));
    }
    payload.insert(
        "localBaseUrl".to_string(),
        Value::String(local_base_url.to_string()),
    );
    // `isinstance(temperature, (int, float)) and not isinstance(temperature, bool)`:
    // a bool is an `int` in Python, so `true` is excluded explicitly — and it is *not*
    // an error, it is simply not forwarded.
    if let Some(Value::Number(number)) = object.get("temperature") {
        if let Some(value) = number.as_f64() {
            if let Some(converted) = serde_json::Number::from_f64(value) {
                payload.insert("temperature".to_string(), Value::Number(converted));
            }
        }
    }
    Ok(Value::Object(payload))
}

fn invalid_payload(message: &str) -> AppError {
    AppError {
        message: message.to_string(),
        code: codes::INVALID_PAYLOAD,
        status: 400,
    }
}

// --- request_base_url --------------------------------------------------------------

/// `host_without_port`: the first comma-separated Host, brackets stripped for IPv6,
/// lowercased.
pub fn host_without_port(value: &str) -> String {
    let host = value.split(',').next().unwrap_or("").trim().to_string();
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_lowercase();
    }
    host.split(':').next().unwrap_or("").to_lowercase()
}

/// `request_port`: the Host header's port, defaulting to 80.
///
/// The oracle prefers `request.scope["server"][1]` — the port the server actually bound —
/// and falls back to the Host header. This handler has no scope to read, and **the two
/// agree whenever a client dialed the port it named**, which is the ordinary case;
/// recorded as a narrowing rather than silently assumed equal.
pub fn request_port(host_header: &str) -> u16 {
    let host = host_header.split(',').next().unwrap_or("").trim();
    // An IPv6 literal keeps its colons inside brackets, so only look past the `]`.
    let after_host = match host.rfind(']') {
        Some(index) => &host[index + 1..],
        None => host,
    };
    after_host
        .strip_prefix(':')
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(80)
}

/// `local_ip()`: the machine's LAN address used by the auth allow-list.
///
/// The oracle prefers a Windows `ipconfig` scan and falls back to the address a UDP
/// socket to the public internet would use. Only the socket half is ported; on a
/// multi-homed host the two can pick different adapters (recorded as a narrowing).
/// The probe socket sends no packet and the result is cached for the oracle's 30
/// seconds.
pub fn local_ip() -> String {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mut guard = match CACHE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let now = Instant::now();
    if let Some((cached_at, cached)) = guard.as_ref() {
        if now.duration_since(*cached_at) < Duration::from_secs(30) {
            return cached.clone();
        }
    }
    let detected = detect_local_ip();
    *guard = Some((now, detected.clone()));
    detected
}

fn detect_local_ip() -> String {
    let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") else {
        return "127.0.0.1".to_string();
    };
    if socket.connect("8.8.8.8:80").is_err() {
        return "127.0.0.1".to_string();
    }
    match socket.local_addr() {
        Ok(std::net::SocketAddr::V4(address)) if is_lan_ip(address.ip()) => {
            address.ip().to_string()
        }
        _ => "127.0.0.1".to_string(),
    }
}

/// `is_lan_ip`: IPv4, not loopback/link-local/unspecified and not a network or
/// broadcast last octet. The oracle applies exactly these rules to both the UDP
/// candidate and each Windows `ipconfig` candidate.
fn is_lan_ip(address: &std::net::Ipv4Addr) -> bool {
    let last_octet = address.octets()[3];
    !address.is_loopback()
        && !address.is_link_local()
        && !address.is_unspecified()
        && last_octet != 0
        && last_octet != 255
}

/// `allowed_auth_hosts`: the loopback names, the configured host, the machine's LAN
/// address and `AUTH_ALLOWED_HOSTS`.
pub fn allowed_auth_hosts() -> std::collections::HashSet<String> {
    let mut hosts: std::collections::HashSet<String> = ["localhost", "127.0.0.1", "::1"]
        .iter()
        .map(|host| (*host).to_string())
        .collect();
    let configured = std::env::var("HOST")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if !configured.is_empty() && configured != "0.0.0.0" {
        hosts.insert(configured);
    }
    hosts.insert(local_ip());
    for host in std::env::var("AUTH_ALLOWED_HOSTS")
        .unwrap_or_default()
        .split(',')
    {
        let host = host.trim().to_lowercase();
        if !host.is_empty() {
            hosts.insert(host);
        }
    }
    hosts
}

/// Mirrors `request_base_url`.
///
/// The Host header is trusted only when it carries no path separator and its host part is
/// in the allow-list; otherwise the payload is told the loopback address rather than the
/// name the client asked for, so a name that resolves elsewhere cannot be reflected into it.
pub fn request_base_url(headers: &axum::http::HeaderMap) -> String {
    let host_header = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !host_header.is_empty()
        && !host_header.contains('/')
        && !host_header.contains('\\')
        && allowed_auth_hosts().contains(&host_without_port(&host_header))
    {
        return format!("http://{host_header}");
    }
    format!("http://127.0.0.1:{}", request_port(&host_header))
}

/// The payload as the internal path renders it, for probes and diagnostics:
/// `json.dumps(value, ensure_ascii=False, sort_keys=True)` — Python's **default**
/// separators, so the rendering is comparable with the oracle's rather than with
/// `serde_json`'s compact default.
///
/// Keys are sorted because this crate builds plain `serde_json::Map`s (ordered by key)
/// while Python's dict keeps insertion order; the field *set* and every value are what
/// the contract is, so the comparison must not depend on the map implementation.
pub fn payload_canonical_json(payload: &Value) -> String {
    OrderedJson::from_value_with_order(&sort_value(payload), &[]).render_default_separators()
}

fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut sorted: Vec<(&String, Value)> = fields
                .iter()
                .map(|(key, item)| (key, sort_value(item)))
                .collect();
            sorted.sort_by(|left, right| left.0.cmp(right.0));
            let mut object = Map::new();
            for (key, item) in sorted {
                object.insert(key.clone(), item);
            }
            Value::Object(object)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::is_lan_ip;

    #[test]
    fn lan_ip_detection_matches_the_oracle_rules() {
        for lan in ["10.1.2.3", "192.168.1.20", "172.16.5.9", "8.8.8.8"] {
            let address: std::net::Ipv4Addr = lan.parse().expect("lan ip");
            assert!(is_lan_ip(&address), "{lan}");
        }
        for refused in [
            "127.0.0.1",
            "169.254.1.2",
            "0.0.0.0",
            "10.0.0.0",
            "10.0.0.255",
        ] {
            let address: std::net::Ipv4Addr = refused.parse().expect("refused ip");
            assert!(!is_lan_ip(&address), "{refused}");
        }
    }

    use super::*;
    use serde_json::json;

    fn router() -> ModelRouterSettings {
        ModelRouterSettings::default()
    }

    fn body(value: Value) -> Result<Value, AppError> {
        openai_to_internal_payload(&value, "http://127.0.0.1:8000", &router())
    }

    #[test]
    fn a_minimal_body_translates_to_the_six_forwarded_fields() {
        let payload = body(json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": " hi "}],
        }))
        .expect("a minimal body is accepted");
        assert_eq!(payload["model"], json!("deepseek-v4-pro"));
        assert_eq!(
            payload["messages"],
            json!([{"role": "user", "content": " hi "}])
        );
        assert_eq!(payload["stream"], json!(false));
        assert_eq!(payload["thinkingEnabled"], json!(false));
        assert_eq!(payload["localBaseUrl"], json!("http://127.0.0.1:8000"));
        assert!(payload.get("temperature").is_none());
        assert_eq!(payload.as_object().map(Map::len), Some(5));
    }

    #[test]
    fn everything_the_facade_does_not_forward_is_dropped() {
        let payload = body(json!({
            "model": "fast",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "t"}}],
            "tool_choice": "auto",
            "max_tokens": 16,
            "top_p": 0.5,
            "reasoning_effort": "high",
            "thinking": {"type": "enabled"},
        }))
        .expect("the body is accepted");
        for dropped in [
            "tools",
            "tool_choice",
            "max_tokens",
            "top_p",
            "reasoning_effort",
            "thinking",
        ] {
            assert!(payload.get(dropped).is_none(), "{dropped} was forwarded");
        }
        // The alias still resolves, because `model` *is* forwarded.
        assert_eq!(payload["model"], json!("deepseek-v4-flash"));
    }

    #[test]
    fn a_falsy_model_falls_back_to_the_default_before_normalization() {
        for falsy in [
            Value::Null,
            json!(""),
            json!(0),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let payload = body(json!({
                "model": falsy,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .expect("a falsy model is not an error");
            assert_eq!(payload["model"], json!(DEFAULT_MODEL), "for {falsy:?}");
        }
        // A truthy non-string is stringified the way `str()` does, then looked up.
        let payload = body(json!({"model": true, "messages": [{"role": "user", "content": "hi"}]}))
            .expect("a truthy bool is accepted");
        assert_eq!(payload["model"], json!("True"));
    }

    #[test]
    fn stream_uses_python_truthiness_so_the_string_false_is_true() {
        for (value, expected) in [
            (json!(true), true),
            (json!(false), false),
            (json!("false"), true),
            (json!(""), false),
            (json!(0), false),
            (json!(1), true),
            (json!([]), false),
            (Value::Null, false),
        ] {
            let payload = body(json!({
                "messages": [{"role": "user", "content": "hi"}],
                "stream": value,
            }))
            .expect("the body is accepted");
            assert_eq!(payload["stream"], json!(expected), "for {value:?}");
        }
        // Absent is `None`, which is falsy.
        let payload =
            body(json!({"messages": [{"role": "user", "content": "hi"}]})).expect("accepted");
        assert_eq!(payload["stream"], json!(false));
    }

    #[test]
    fn temperature_is_forwarded_only_for_real_numbers() {
        assert_eq!(
            body(json!({"messages": [{"role": "user", "content": "hi"}], "temperature": 0.5}))
                .unwrap()["temperature"],
            json!(0.5)
        );
        // `bool` is an `int` in Python, hence the explicit exclusion; a string, an
        // array and null are all simply not forwarded rather than refused.
        for ignored in [
            json!(true),
            json!(false),
            json!("0.5"),
            json!([0.5]),
            Value::Null,
        ] {
            let payload = body(json!({
                "messages": [{"role": "user", "content": "hi"}],
                "temperature": ignored,
            }))
            .unwrap();
            assert!(
                payload.get("temperature").is_none(),
                "temperature was forwarded for {ignored:?}"
            );
        }
        // `0` is a real number and is forwarded.
        assert_eq!(
            body(json!({"messages": [{"role": "user", "content": "hi"}], "temperature": 0}))
                .unwrap()["temperature"],
            json!(0.0)
        );
    }

    #[test]
    fn the_two_refusals_carry_invalid_payload_at_400() {
        for (value, message) in [
            (json!([]), "Request body must be a JSON object"),
            (json!("x"), "Request body must be a JSON object"),
            (json!(1), "Request body must be a JSON object"),
            (Value::Null, "Request body must be a JSON object"),
            (json!({}), "messages must be a non-empty array"),
            (
                json!({"messages": []}),
                "messages must be a non-empty array",
            ),
            (
                json!({"messages": "hi"}),
                "messages must be a non-empty array",
            ),
            (
                json!({"messages": {"role": "user"}}),
                "messages must be a non-empty array",
            ),
        ] {
            let error =
                openai_to_internal_payload(&value, "", &router()).expect_err("the body is refused");
            assert_eq!(error.message, message, "for {value:?}");
            assert_eq!(error.code, codes::INVALID_PAYLOAD);
            assert_eq!(error.status, 400);
        }
    }

    #[test]
    fn messages_are_forwarded_verbatim_rather_than_normalized() {
        // The facade does not validate or normalize turns; `build_deepseek_request`
        // does. A blank-content turn, a `tool` turn and a non-object entry all survive
        // this layer, which is what makes the validation single-sourced there.
        let messages = json!([
            {"role": "user", "content": "  "},
            {"role": "tool", "content": "x"},
            "not-an-object",
            {"role": "assistant", "content": null},
        ]);
        let payload = body(json!({"messages": messages})).expect("accepted");
        assert_eq!(payload["messages"], messages);
    }
}

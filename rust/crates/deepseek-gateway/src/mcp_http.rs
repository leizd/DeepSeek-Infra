//! HTTP binding for the stateless MCP revision (`2026-07-28`) and the Streamable HTTP
//! legacy Tool Hub (`2024-11-05` / `2025-03-26` / `2025-06-18` / `2025-11-25`).

use axum::{
    Extension, Json,
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{auth, mcp_elicitation, mcp_hub, mcp_oauth};

pub(crate) const PROTOCOL_VERSION: &str = "2026-07-28";
pub(crate) const SUPPORTED_LEGACY_VERSIONS: [&str; 4] =
    ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const VERSION_HEADER: &str = "mcp-protocol-version";
const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";
const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_META: &str = "io.modelcontextprotocol/serverInfo";
const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn credible_origin(headers: &HeaderMap) -> bool {
    if !auth::public_host_allowed(headers) {
        return false;
    }
    if !headers.contains_key(header::ORIGIN) {
        return true;
    }
    single_header(headers, "origin")
        .and_then(|value| value.parse::<Uri>().ok())
        .is_some_and(|origin| {
            matches!(origin.scheme_str(), Some("https" | "http"))
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.authority().is_some_and(|authority| {
                    let value = authority.as_str();
                    !value.contains('@')
                        && single_header(headers, "host")
                            .is_some_and(|host| host.eq_ignore_ascii_case(value))
                })
        })
}

fn modern_headers(headers: &HeaderMap) -> bool {
    headers.contains_key(METHOD_HEADER)
        || headers.contains_key(NAME_HEADER)
        || (headers.contains_key(VERSION_HEADER)
            && !single_header(headers, VERSION_HEADER)
                .is_some_and(|version| SUPPORTED_LEGACY_VERSIONS.contains(&version)))
}

fn decoded_name(value: &str) -> Option<String> {
    match value
        .strip_prefix("=?base64?")
        .and_then(|body| body.strip_suffix("?="))
    {
        Some(body) => String::from_utf8(STANDARD.decode(body).ok()?).ok(),
        None => Some(value.to_string()),
    }
}

fn accepts(headers: &HeaderMap, format: &str) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|range| {
            let mut parts = range.split(';').map(str::trim);
            let media = parts.next().unwrap_or_default();
            (media.eq_ignore_ascii_case(format) || media == "*/*")
                && parts
                    .filter_map(|part| part.strip_prefix("q="))
                    .all(|weight| weight.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0))
        })
}

fn header_mismatch(id: &Value, name: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(mcp_hub::rpc_error(
            id,
            -32020,
            &format!("Missing or mismatched {name} header"),
            None,
        )),
    )
        .into_response()
}

fn invalid_request(id: &Value, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(mcp_hub::rpc_error(id, -32600, message, None)),
    )
        .into_response()
}

pub(crate) async fn get(headers: HeaderMap) -> Response {
    if !credible_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
        Json(json!({
            "error": "Stateless MCP Streamable HTTP transport does not expose a standalone GET SSE stream",
            "code": "method_not_allowed",
        })),
    )
        .into_response()
}

pub(crate) async fn delete(headers: HeaderMap) -> Response {
    if !credible_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn post_route(
    grant: Option<Extension<mcp_oauth::OAuthGrant>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    post_with_grant(grant.map(|Extension(value)| value), headers, body).await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn post(headers: HeaderMap, body: Bytes) -> Response {
    post_with_grant(None, headers, body).await
}

async fn post_with_grant(
    grant: Option<mcp_oauth::OAuthGrant>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !credible_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let modern = modern_headers(&headers);
    let message = match mcp_hub::parse_mcp_bytes(&body) {
        Ok(message) => message,
        Err((_, error)) => {
            let status = if modern {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            };
            return (status, Json(error)).into_response();
        }
    };
    if modern
        || message["params"]["_meta"].get(VERSION_META).is_some()
        || message["method"] == "server/discover"
    {
        return modern_post(grant.as_ref(), &headers, &message).await;
    }
    legacy_post(grant.as_ref(), &headers, &message).await
}

async fn legacy_post(
    grant: Option<&mcp_oauth::OAuthGrant>,
    headers: &HeaderMap,
    message: &Value,
) -> Response {
    if message["method"] == "tools/call" {
        if let Some(tool_name) = message["params"]["name"].as_str() {
            let is_mutating = mcp_hub::is_tool_mutating(tool_name);
            if let Err(challenge) = mcp_oauth::authorize_tool_call(grant, tool_name, is_mutating) {
                return challenge;
            }
        }
    }
    let Some(result) = mcp_hub::handle_mcp_message_async(message).await else {
        return StatusCode::ACCEPTED.into_response();
    };
    let requested = single_header(headers, VERSION_HEADER);
    let version: &'static str = SUPPORTED_LEGACY_VERSIONS
        .iter()
        .copied()
        .find(|candidate| Some(*candidate) == requested)
        .unwrap_or(mcp_hub::MCP_PROTOCOL_VERSION);
    let version_header = HeaderName::from_static(VERSION_HEADER);
    let version_value = HeaderValue::from_static(version);
    let sse_only = accepts(headers, SSE) && !accepts(headers, JSON);
    if sse_only {
        return (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(SSE)),
                (header::VARY, HeaderValue::from_static("Accept")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (version_header, version_value),
            ],
            format!("event: message\ndata: {result}\n\n"),
        )
            .into_response();
    }
    (
        [
            (header::VARY, HeaderValue::from_static("Accept")),
            (version_header, version_value),
        ],
        Json(result),
    )
        .into_response()
}

async fn modern_post(
    grant: Option<&mcp_oauth::OAuthGrant>,
    headers: &HeaderMap,
    message: &Value,
) -> Response {
    if !single_header(headers, "content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case(JSON)
    }) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let accepts_json = accepts(headers, JSON);
    let accepts_sse = accepts(headers, SSE);
    if !accepts_json && !accepts_sse {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    let id = &message["id"];
    let Some(method) = message["method"]
        .as_str()
        .filter(|method| !method.is_empty())
    else {
        return invalid_request(id, "A JSON-RPC method is required");
    };
    let notification = message.get("id").is_none();
    if message["jsonrpc"] != "2.0"
        || (notification && !method.starts_with("notifications/"))
        || (!notification
            && (method.starts_with("notifications/")
                || !(id.is_string() || id.is_i64() || id.is_u64())))
    {
        return invalid_request(id, "Invalid JSON-RPC request");
    }
    let params = &message["params"];
    let meta = &params["_meta"];
    let Some(version) = single_header(headers, VERSION_HEADER)
        .filter(|value| meta[VERSION_META].as_str() == Some(*value))
    else {
        return header_mismatch(id, VERSION_HEADER);
    };
    if version != PROTOCOL_VERSION {
        return (
            StatusCode::BAD_REQUEST,
            Json(mcp_hub::rpc_error(
                id,
                -32022,
                "Unsupported protocol version",
                Some(json!({"supported": [PROTOCOL_VERSION], "requested": version})),
            )),
        )
            .into_response();
    }
    if single_header(headers, METHOD_HEADER) != Some(method) {
        return header_mismatch(id, METHOD_HEADER);
    }
    if let Some(field) = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    } {
        let name = single_header(headers, NAME_HEADER).and_then(decoded_name);
        if name.is_none() || name.as_deref() != params[field].as_str() {
            return header_mismatch(id, NAME_HEADER);
        }
    }
    if !meta[CAPABILITIES_META].is_object() {
        return invalid_request(id, "Client capabilities metadata must be an object");
    }
    if notification {
        return StatusCode::ACCEPTED.into_response();
    }
    if method == "tools/call" {
        if let Some(tool_name) = params["name"].as_str() {
            let is_mutating = if tool_name == crate::mcp_log_summary::NAME {
                false
            } else if tool_name == mcp_elicitation::GUIDED_TEST_NAME {
                true
            } else {
                mcp_hub::is_tool_mutating(tool_name)
            };
            if let Err(challenge) = mcp_oauth::authorize_tool_call(grant, tool_name, is_mutating) {
                return challenge;
            }
        }
    }
    let server = mcp_hub::initialize();
    let mut response = match method {
        "server/discover" => mcp_hub::rpc_result(
            id,
            json!({
                "supportedVersions": [PROTOCOL_VERSION],
                "capabilities": server["capabilities"],
                "instructions": server["instructions"],
            }),
        ),
        "initialize" => mcp_hub::rpc_error(id, -32601, "Method not found", None),
        "tools/call" if params["name"] == crate::mcp_log_summary::NAME => {
            crate::mcp_log_summary::handle(headers, message, &meta[CAPABILITIES_META]).await
        }
        "tools/call" if params["name"] == mcp_elicitation::GUIDED_TEST_NAME => {
            mcp_elicitation::handle_guided_test(headers, message, &meta[CAPABILITIES_META]).await
        }
        "tools/call" if mcp_elicitation::is_approval_continuation(params) => {
            mcp_elicitation::handle_approval_continuation(
                headers,
                message,
                &meta[CAPABILITIES_META],
            )
            .await
        }
        _ => match mcp_hub::handle_mcp_message_async(message).await {
            Some(value) => {
                if method == "tools/call" {
                    mcp_elicitation::maybe_prompt_tool_approval(
                        headers,
                        message,
                        &meta[CAPABILITIES_META],
                        &value,
                    )
                    .unwrap_or(value)
                } else {
                    value
                }
            }
            None => return invalid_request(id, "Expected a JSON-RPC response"),
        },
    };
    if response["error"]["code"] == -32601 {
        return (StatusCode::NOT_FOUND, Json(response)).into_response();
    }
    if response["error"]["code"] == -32021 {
        return (StatusCode::BAD_REQUEST, Json(response)).into_response();
    }
    if let Some(result) = response.get_mut("result") {
        if method == "tools/list" {
            if let Some(tools) = result["tools"].as_array_mut() {
                let has_query_logs = tools
                    .iter()
                    .any(|tool| tool["name"] == "mcp__stateless__query_logs");
                let has_start_test = tools
                    .iter()
                    .any(|tool| tool["name"] == "mcp__stateless__start_test_run");
                if has_query_logs
                    && !tools
                        .iter()
                        .any(|tool| tool["name"] == crate::mcp_log_summary::NAME)
                {
                    tools.extend(crate::mcp_log_summary::definition(
                        headers,
                        &meta[CAPABILITIES_META],
                    ));
                }
                if has_start_test
                    && !tools
                        .iter()
                        .any(|tool| tool["name"] == mcp_elicitation::GUIDED_TEST_NAME)
                {
                    tools.extend(mcp_elicitation::guided_test_definition(
                        headers,
                        &meta[CAPABILITIES_META],
                    ));
                }
                tools.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
            }
        }
        // The modern revision requires explicit cache hints on these results.
        // https://modelcontextprotocol.io/specification/2026-07-28/server/tools
        if matches!(
            method,
            "server/discover"
                | "tools/list"
                | "prompts/list"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
        ) {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        if result.get("resultType").is_none() {
            result["resultType"] = json!("complete");
        }
        result["_meta"][SERVER_META] = server["serverInfo"].clone();
    }
    let version_header = HeaderName::from_static(VERSION_HEADER);
    let version_value = HeaderValue::from_static(PROTOCOL_VERSION);
    if accepts_json {
        return (
            [
                (header::VARY, HeaderValue::from_static("Accept")),
                (version_header, version_value),
            ],
            Json(response),
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(SSE)),
            (header::VARY, HeaderValue::from_static("Accept")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (version_header, version_value),
        ],
        format!("event: message\ndata: {response}\n\n"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    fn request(method: &str, params: Value) -> (HeaderMap, Value) {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(JSON));
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(
            VERSION_HEADER,
            header::HeaderValue::from_static(PROTOCOL_VERSION),
        );
        headers.insert(METHOD_HEADER, method.parse().unwrap());
        let mut message = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        message["params"]["_meta"] = json!({
            VERSION_META: PROTOCOL_VERSION,
            CAPABILITIES_META: {},
        });
        (headers, message)
    }

    async fn send(headers: HeaderMap, input: Value) -> Response {
        post(headers, Bytes::from(input.to_string())).await
    }

    async fn read_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), 1_048_576).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn modern_discovery_and_tool_listing_are_stateless() {
        let (headers, input) = request("server/discover", json!({}));
        let response = send(headers, input).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("mcp-session-id"));
        let result = read_json(response).await["result"].clone();
        assert_eq!(result["supportedVersions"], json!([PROTOCOL_VERSION]));
        assert_eq!(result["_meta"][SERVER_META]["name"], "deepseek-infra");
        assert_eq!(result["resultType"], "complete");
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(result["ttlMs"], 0);

        let (mut headers, input) = request("tools/list", json!({}));
        headers.insert(header::ACCEPT, header::HeaderValue::from_static(SSE));
        let response = send(headers, input).await;
        assert_eq!(response.headers()[header::CONTENT_TYPE], SSE);
        let bytes = to_bytes(response.into_body(), 1_048_576).await.unwrap();
        let raw = String::from_utf8(bytes.to_vec()).unwrap();
        let data = raw.strip_prefix("event: message\ndata: ").unwrap();
        let message: Value = serde_json::from_str(data).unwrap();
        assert_eq!(message["result"]["cacheScope"], "private");
        assert_eq!(message["result"]["ttlMs"], 0);
        let tools = message["result"]["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        assert!(
            tools
                .windows(2)
                .all(|pair| pair[0]["name"].as_str() <= pair[1]["name"].as_str())
        );
    }

    #[tokio::test]
    async fn modern_rejects_header_disagreement_and_negotiates_unknown_versions() {
        let (mut headers, input) = request("tools/call", json!({"name": "search_files"}));
        headers.insert(
            NAME_HEADER,
            header::HeaderValue::from_static("another_tool"),
        );
        let response = send(headers, input).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(response).await["error"]["code"], -32020);
        assert_eq!(decoded_name("=?base64?5bel5YW3?=").as_deref(), Some("工具"));

        let (mut headers, mut input) = request("server/discover", json!({}));
        headers.insert(
            VERSION_HEADER,
            header::HeaderValue::from_static("2027-08-01"),
        );
        input["params"]["_meta"][VERSION_META] = json!("2027-08-01");
        let response = send(headers, input).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = read_json(response).await["error"].clone();
        assert_eq!(error["code"], -32022);
        assert_eq!(error["data"]["supported"], json!([PROTOCOL_VERSION]));

        let (mut headers, input) = request("ping", json!({}));
        headers.insert(
            header::ORIGIN,
            header::HeaderValue::from_static("https://example.com"),
        );
        headers.insert(header::HOST, header::HeaderValue::from_static("127.0.0.1"));
        assert_eq!(send(headers, input).await.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn legacy_initialize_keeps_the_frozen_response_shape() {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let response = send(HeaderMap::new(), request.clone()).await;
        let body = read_json(response).await;
        assert_eq!(
            body["result"]["protocolVersion"],
            mcp_hub::MCP_PROTOCOL_VERSION
        );
        assert!(body["result"].get("resultType").is_none());

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            header::HeaderValue::from_static("https://example.com"),
        );
        headers.insert(header::HOST, header::HeaderValue::from_static("127.0.0.1"));
        assert_eq!(send(headers, request).await.status(), StatusCode::FORBIDDEN);
    }
}

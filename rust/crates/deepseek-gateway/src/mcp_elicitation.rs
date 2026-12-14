//! Request-scoped MCP `2026-07-28` Elicitation continuations:
//! 1. Interactive BLAKE2b-MAC sealed approval for any `ToolPolicy` confirmation-gated tool.
//! 2. Guided stateless test execution (`mcp__stateless__run_guided_test`) fused with
//!    `deepseek-stateless-mcp` and `stateless://tasks/{taskId}` MCP resources.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use blake2::{Blake2bMac512, digest::Mac};
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::tool_policy::normalized_args_hash;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::mcp_hub;

pub(crate) const GUIDED_TEST_NAME: &str = "mcp__stateless__run_guided_test";
const APPROVAL_PREFIX: &str = "appr.";
const GUIDED_TEST_PREFIX: &str = "gtest.";
const CONFIRM_KEY: &str = "confirm_tool";
const TEST_FORM_KEY: &str = "configure_test_run";
const MAX_STATE_TOKEN_LEN: usize = 1_536;
const CONTINUATION_TTL_SECONDS: u64 = 600;

#[derive(Serialize, Deserialize)]
struct ApprovalState {
    tool: String,
    args_hash: String,
    expires: u64,
}

#[derive(Serialize, Deserialize)]
struct GuidedTestState {
    idempotency_key: String,
    default_target: String,
    expires: u64,
}

pub(crate) fn continuation_key() -> Option<Zeroizing<String>> {
    for env_name in ["MCP_STATELESS_SUMMARY_KEY", "MCP_CONTINUATION_KEY"] {
        if let Ok(value) = std::env::var(env_name) {
            if (32..=64).contains(&value.len()) {
                return Some(Zeroizing::new(value));
            }
        }
    }
    None
}

pub(crate) fn continuation_key_configured() -> bool {
    continuation_key().is_some()
}

struct Binding {
    key: Zeroizing<String>,
    credential: Zeroizing<String>,
}

impl Binding {
    fn new(headers: &HeaderMap) -> Option<Self> {
        let key = continuation_key()?;
        let credential = Zeroizing::new(crate::auth::token_from_headers(headers));
        (!credential.is_empty()).then_some(Self { key, credential })
    }

    fn mac(&self, domain: &[u8], body: &[u8]) -> Blake2bMac512 {
        let mut mac = Blake2bMac512::new_from_slice(self.key.as_bytes())
            .expect("validated BLAKE2b key length");
        mac.update(domain);
        mac.update(&(self.credential.len() as u64).to_be_bytes());
        mac.update(self.credential.as_bytes());
        mac.update(body);
        mac
    }

    fn seal<T: Serialize>(&self, prefix: &str, domain: &[u8], state: &T) -> String {
        let body = serde_json::to_vec(state).expect("serializable continuation state");
        let tag = self.mac(domain, &body).finalize().into_bytes();
        format!(
            "{prefix}{}.{}",
            URL_SAFE_NO_PAD.encode(body),
            URL_SAFE_NO_PAD.encode(tag)
        )
    }

    fn open<T: for<'de> Deserialize<'de>>(
        &self,
        prefix: &str,
        domain: &[u8],
        token: &str,
    ) -> Option<T> {
        if token.len() > MAX_STATE_TOKEN_LEN {
            return None;
        }
        let rest = token.strip_prefix(prefix)?;
        let (body, tag) = rest.split_once('.')?;
        let body = URL_SAFE_NO_PAD.decode(body).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        self.mac(domain, &body).verify_slice(&tag).ok()?;
        serde_json::from_slice(&body).ok()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn supports_form_elicitation(capabilities: &Value) -> bool {
    capabilities["elicitation"]["form"].is_object()
}

fn tool_text(id: &Value, text: &str, is_error: bool) -> Value {
    mcp_hub::rpc_result(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "isError": is_error,
        }),
    )
}

fn input_required(id: &Value, key: &str, input: Value, state: String) -> Value {
    mcp_hub::rpc_result(
        id,
        json!({
            "resultType": "input_required",
            "inputRequests": {key: input},
            "requestState": state,
        }),
    )
}

pub(crate) fn is_approval_continuation(params: &Value) -> bool {
    params["requestState"]
        .as_str()
        .is_some_and(|token| token.starts_with(APPROVAL_PREFIX))
        || params["inputResponses"].get(CONFIRM_KEY).is_some()
}

fn preview_arguments(arguments: &Value) -> String {
    let raw = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
    let truncated: String = raw.chars().take(180).collect();
    if raw.chars().count() > 180 {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// If a tool call was refused by `ToolPolicy` solely for `requires_confirmation` and the
/// MCP `2026-07-28` client advertises form elicitation, upgrade the refusal into a
/// cryptographically bound `input_required` confirmation prompt.
pub(crate) fn maybe_prompt_tool_approval(
    headers: &HeaderMap,
    message: &Value,
    capabilities: &Value,
    response: &Value,
) -> Option<Value> {
    if !supports_form_elicitation(capabilities) {
        return None;
    }
    let binding = Binding::new(headers)?;
    let result = response.get("result")?;
    if result.get("isError") != Some(&Value::Bool(true)) {
        return None;
    }
    let structured = result.get("structuredContent")?;
    if structured.get("code").and_then(Value::as_str) != Some("requires_confirmation") {
        return None;
    }
    let params = &message["params"];
    let tool = params["name"].as_str()?.trim();
    if tool.is_empty() {
        return None;
    }
    let arguments = params
        .get("arguments")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let risk = structured["risk"]
        .as_str()
        .or_else(|| structured["policy"]["risk"].as_str())
        .unwrap_or("high");
    let state = ApprovalState {
        tool: tool.to_owned(),
        args_hash: normalized_args_hash(Some(&arguments)),
        expires: now() + CONTINUATION_TTL_SECONDS,
    };
    let preview = preview_arguments(&arguments);
    let token = binding.seal(APPROVAL_PREFIX, b"deepseek-mcp-tool-approval-v1\0", &state);
    Some(input_required(
        &message["id"],
        CONFIRM_KEY,
        json!({
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": format!(
                    "Approve {risk}-risk tool '{tool}' with arguments {preview}?"
                ),
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "approve": {
                            "type": "boolean",
                            "title": format!("Approve execution of {tool}"),
                        }
                    },
                    "required": ["approve"],
                },
            },
        }),
        token,
    ))
}

pub(crate) async fn handle_approval_continuation(
    headers: &HeaderMap,
    message: &Value,
    capabilities: &Value,
) -> Value {
    let id = &message["id"];
    if !supports_form_elicitation(capabilities) {
        return mcp_hub::rpc_error(
            id,
            -32021,
            "Client must support form elicitation for tool approval",
            Some(json!({"requiredCapabilities": {"elicitation": {"form": {}}}})),
        );
    }
    let Some(binding) = Binding::new(headers) else {
        return mcp_hub::rpc_error(
            id,
            -32601,
            "Tool approval continuation is unavailable",
            None,
        );
    };
    let params = &message["params"];
    let tool = params["name"].as_str().unwrap_or("").trim();
    let arguments = params
        .get("arguments")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let current_hash = normalized_args_hash(Some(&arguments));
    let Some(state) = params["requestState"]
        .as_str()
        .and_then(|token| {
            binding.open::<ApprovalState>(
                APPROVAL_PREFIX,
                b"deepseek-mcp-tool-approval-v1\0",
                token,
            )
        })
        .filter(|state| {
            state.expires > now() && state.tool == tool && state.args_hash == current_hash
        })
    else {
        return mcp_hub::rpc_error(
            id,
            -32602,
            "Invalid or expired tool approval continuation",
            None,
        );
    };
    let reply = &params["inputResponses"][CONFIRM_KEY];
    if reply["action"] != "accept" || reply["content"]["approve"] != true {
        return tool_text(id, "Tool execution was declined by the user", true);
    }
    let mut approved_message = message.clone();
    if let Some(params_obj) = approved_message["params"].as_object_mut() {
        params_obj.remove("requestState");
        params_obj.remove("inputResponses");
        let meta = params_obj
            .entry("_meta".to_string())
            .or_insert_with(|| json!({}));
        if let Some(meta_obj) = meta.as_object_mut() {
            let approved = meta_obj
                .entry("approvedTools".to_string())
                .or_insert_with(|| json!([]));
            if let Some(list) = approved.as_array_mut() {
                if !list
                    .iter()
                    .any(|entry| entry.as_str() == Some(state.tool.as_str()))
                {
                    list.push(json!(state.tool));
                }
            }
        }
    }
    mcp_hub::handle_mcp_message_async(&approved_message)
        .await
        .unwrap_or_else(|| {
            mcp_hub::rpc_error(id, -32603, "Approved tool produced no response", None)
        })
}

pub(crate) fn guided_test_definition(headers: &HeaderMap, capabilities: &Value) -> Option<Value> {
    if Binding::new(headers).is_none() || !supports_form_elicitation(capabilities) {
        return None;
    }
    Some(json!({
        "name": GUIDED_TEST_NAME,
        "description": "Interactively confirm test parameters via form elicitation and queue an idempotent durable test run on deepseek-stateless-mcp",
        "inputSchema": {
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "Optional default test target path"},
                "timeoutSeconds": {"type": "integer", "minimum": 1, "maximum": 3600, "default": 300},
            },
            "additionalProperties": false,
        },
        "annotations": {
            "readOnlyHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        },
    }))
}

pub(crate) async fn handle_guided_test(
    headers: &HeaderMap,
    message: &Value,
    capabilities: &Value,
) -> Value {
    let id = &message["id"];
    let Some(binding) = Binding::new(headers) else {
        return mcp_hub::rpc_error(id, -32601, "Guided test runner is unavailable", None);
    };
    if !supports_form_elicitation(capabilities) {
        return mcp_hub::rpc_error(
            id,
            -32021,
            "Client must support form elicitation",
            Some(json!({"requiredCapabilities": {"elicitation": {"form": {}}}})),
        );
    }
    let params = &message["params"];
    let arguments = &params["arguments"];
    let default_target = arguments
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let default_timeout = arguments
        .get("timeoutSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(300)
        .clamp(1, 3_600);
    let responses = &params["inputResponses"];
    if params.get("requestState").is_none() && responses.is_null() {
        let nonce = SystemEntropy
            .new_id()
            .unwrap_or_else(|_| format!("{:x}", now()));
        let state = GuidedTestState {
            idempotency_key: format!("guided-{nonce}"),
            default_target: default_target.clone(),
            expires: now() + CONTINUATION_TTL_SECONDS,
        };
        let mut target_prop = json!({
            "type": "string",
            "title": "Test target path",
            "minLength": 1,
            "maxLength": 500,
        });
        if !default_target.is_empty() {
            target_prop["default"] = json!(default_target);
        }
        return input_required(
            id,
            TEST_FORM_KEY,
            json!({
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Confirm the target and options to launch a durable test run on deepseek-stateless-mcp.",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "target": target_prop,
                            "keyword": {"type": "string", "title": "Optional keyword filter"},
                            "markers": {"type": "string", "title": "Optional marker filter"},
                            "timeoutSeconds": {
                                "type": "integer",
                                "title": "Timeout in seconds",
                                "minimum": 1,
                                "maximum": 3600,
                                "default": default_timeout,
                            },
                            "confirm": {"type": "boolean", "title": "Start durable test run"},
                        },
                        "required": ["target", "confirm"],
                    },
                },
            }),
            binding.seal(GUIDED_TEST_PREFIX, b"deepseek-mcp-guided-test-v1\0", &state),
        );
    }
    let Some(state) = params["requestState"]
        .as_str()
        .and_then(|token| {
            binding.open::<GuidedTestState>(
                GUIDED_TEST_PREFIX,
                b"deepseek-mcp-guided-test-v1\0",
                token,
            )
        })
        .filter(|state| state.expires > now() && state.default_target == default_target)
    else {
        return mcp_hub::rpc_error(
            id,
            -32602,
            "Invalid or expired guided test continuation",
            None,
        );
    };
    let reply = &responses[TEST_FORM_KEY];
    if reply["action"] != "accept" || reply["content"]["confirm"] != true {
        return tool_text(id, "The durable test run was not started", true);
    }
    let content = &reply["content"];
    let target = content["target"].as_str().unwrap_or("").trim();
    if target.is_empty() || target.chars().count() > 500 {
        return mcp_hub::rpc_error(id, -32602, "A valid test target is required", None);
    }
    let timeout_seconds = content
        .get("timeoutSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout);
    if !(1..=3_600).contains(&timeout_seconds) {
        return mcp_hub::rpc_error(id, -32602, "timeoutSeconds is out of range", None);
    }
    let mut call_args = json!({
        "idempotencyKey": state.idempotency_key,
        "target": target,
        "timeoutSeconds": timeout_seconds,
    });
    if let Some(keyword) = content
        .get("keyword")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        call_args["keyword"] = json!(keyword);
    }
    if let Some(markers) = content
        .get("markers")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        call_args["markers"] = json!(markers);
    }
    let mut meta = params["_meta"].clone();
    if !meta.is_object() {
        meta = json!({});
    }
    if let Some(meta_obj) = meta.as_object_mut() {
        let approved = meta_obj
            .entry("approvedTools".to_string())
            .or_insert_with(|| json!([]));
        if let Some(list) = approved.as_array_mut() {
            list.push(json!("mcp__stateless__start_test_run"));
        }
    }
    let start_msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "mcp__stateless__start_test_run",
            "arguments": call_args,
            "_meta": meta,
        },
    });
    let Some(response) = mcp_hub::handle_mcp_message_async(&start_msg).await else {
        return tool_text(id, "Failed to start durable test run", true);
    };
    if response["result"]["isError"] != false {
        return response;
    }
    let inner = &response["result"]["structuredContent"]["result"];
    let parsed: Value = inner
        .get("structuredContent")
        .cloned()
        .or_else(|| {
            inner["content"][0]["text"]
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
        })
        .unwrap_or_else(|| json!({}));
    let task_id = parsed["taskId"].as_str().unwrap_or("");
    let status = parsed["status"].as_str().unwrap_or("queued");
    let resource_uri = if task_id.is_empty() {
        String::new()
    } else {
        format!("stateless://tasks/{task_id}")
    };
    let logs_uri = if task_id.is_empty() {
        String::new()
    } else {
        format!("stateless://tasks/{task_id}/logs")
    };
    let mut out = tool_text(
        id,
        &format!("Queued durable test run {task_id} (status: {status})."),
        false,
    );
    out["result"]["structuredContent"] = json!({
        "taskId": task_id,
        "status": status,
        "deduplicated": parsed["deduplicated"].as_bool().unwrap_or(false),
        "attempts": parsed["attempts"],
        "idempotencyKey": state.idempotency_key,
        "resourceUri": resource_uri,
        "logsResourceUri": logs_uri,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    #[test]
    fn approval_continuation_binds_credential_tool_and_arguments() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer caller-token"),
        );
        let binding = Binding {
            key: Zeroizing::new("a".repeat(32)),
            credential: Zeroizing::new(crate::auth::token_from_headers(&headers)),
        };
        let args = json!({"path": "/tmp/a"});
        let state = ApprovalState {
            tool: "mcp__ext__danger".into(),
            args_hash: normalized_args_hash(Some(&args)),
            expires: now() + 300,
        };
        let sealed = binding.seal(APPROVAL_PREFIX, b"deepseek-mcp-tool-approval-v1\0", &state);
        assert!(sealed.starts_with(APPROVAL_PREFIX));
        let opened: ApprovalState = binding
            .open(APPROVAL_PREFIX, b"deepseek-mcp-tool-approval-v1\0", &sealed)
            .unwrap();
        assert_eq!(opened.tool, "mcp__ext__danger");
        assert_eq!(opened.args_hash, normalized_args_hash(Some(&args)));

        // Different bearer credential cannot open the sealed approval token.
        let other = Binding {
            key: Zeroizing::new("a".repeat(32)),
            credential: Zeroizing::new("different-token".into()),
        };
        assert!(
            other
                .open::<ApprovalState>(APPROVAL_PREFIX, b"deepseek-mcp-tool-approval-v1\0", &sealed)
                .is_none()
        );
    }
}

//! Public A2A wire revisions for the same Go-owned task lifecycle.

use axum::http::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wire {
    V03,
    V1,
}

impl Wire {
    pub(super) fn version_header(self) -> &'static str {
        match self {
            Self::V03 => "0.3.0",
            Self::V1 => "1.0",
        }
    }

    pub(super) fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let mut versions = headers.get_all("a2a-version").iter();
        let version = versions.next().map(|value| value.to_str().ok());
        if versions.next().is_some() {
            return None;
        }
        match version {
            None | Some(Some("0.3" | "0.3.0")) => Some(Self::V03),
            Some(Some("1.0")) => Some(Self::V1),
            _ => None,
        }
    }

    pub(super) fn card(self, mut legacy: Value) -> Value {
        if self == Self::V1 {
            let url = legacy["url"].clone();
            let card = legacy.as_object_mut().expect("agent card object");
            card.remove("protocolVersion");
            card.remove("preferredTransport");
            card.remove("url");
            legacy["supportedInterfaces"] = json!([{
                "url": url,
                "protocolBinding": "JSONRPC",
                "protocolVersion": "1.0",
            }]);
            legacy["capabilities"]
                .as_object_mut()
                .expect("agent capabilities")
                .remove("stateTransitionHistory");
        }
        legacy
    }

    pub(super) fn translate(self, message: &mut Value) -> Result<(), (i64, &'static str)> {
        if self == Self::V03 {
            return Ok(());
        }
        let method = message["method"]
            .as_str()
            .ok_or((-32600, "A JSON-RPC method is required"))?;
        let translated = match method {
            "SendMessage" => "message/send",
            "SendStreamingMessage" => "message/stream",
            "GetTask" => "tasks/get",
            "CancelTask" => "tasks/cancel",
            "SubscribeToTask" => "tasks/resubscribe",
            "ListTasks" => "tasks/list",
            "GetExtendedAgentCard" => "agent/getAuthenticatedExtendedCard",
            _ => return Err((-32601, "Method not found")),
        };
        let optional_params = matches!(
            translated,
            "tasks/list" | "agent/getAuthenticatedExtendedCard"
        );
        if optional_params && (message.get("params").is_none() || message["params"].is_null()) {
            message["params"] = json!({});
        }
        let params = message
            .get_mut("params")
            .filter(|value| value.is_object())
            .ok_or((-32602, "params must be an object"))?;
        if !params["tenant"].is_null() && params["tenant"] != "" {
            return Err((
                -32602,
                "Use the tenant-free interface described in the agent card",
            ));
        }
        if params
            .get("historyLength")
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err((-32602, "historyLength must be a non-negative integer"));
        }
        if translated == "tasks/list" {
            if let Some(page_size) = params.get("pageSize").cloned() {
                if page_size.as_u64().is_none() {
                    return Err((-32602, "pageSize must be a non-negative integer"));
                }
                if params.get("limit").is_none() {
                    params["limit"] = page_size;
                }
            }
            if params
                .get("limit")
                .is_some_and(|value| value.as_u64().is_none())
            {
                return Err((-32602, "limit must be a non-negative integer"));
            }
        }
        if matches!(translated, "message/send" | "message/stream") {
            let mode = &params["configuration"];
            if params.get("configuration").is_some() && !mode.is_object() {
                return Err((-32602, "configuration must be an object"));
            }
            if mode.get("taskPushNotificationConfig").is_some()
                || mode.get("pushNotificationConfig").is_some()
            {
                return Err((-32003, "Push notifications are unavailable"));
            }
            if mode.get("returnImmediately").is_some() && !mode["returnImmediately"].is_boolean() {
                return Err((-32602, "returnImmediately must be a boolean"));
            }
            if mode
                .get("historyLength")
                .is_some_and(|value| value.as_u64().is_none())
            {
                return Err((-32602, "historyLength must be a non-negative integer"));
            }
            if mode.get("acceptedOutputModes").is_some_and(|value| {
                !value.as_array().is_some_and(|modes| {
                    modes.is_empty()
                        || modes
                            .iter()
                            .any(|entry| entry == "text/plain" || entry == "application/json")
                })
            }) {
                return Err((-32005, "This agent returns text/plain"));
            }
            let incoming = params
                .get_mut("message")
                .filter(|value| value.is_object())
                .ok_or((-32602, "message must be an object"))?;
            if incoming["role"] != "ROLE_USER"
                || incoming["messageId"]
                    .as_str()
                    .is_none_or(|id| id.trim().is_empty() || id.len() > 256)
            {
                return Err((-32602, "ROLE_USER and a messageId are required"));
            }
            if !incoming["taskId"].is_null() && incoming["taskId"] != "" {
                return Err((
                    -32004,
                    "Use contextId to send a new message in an existing context",
                ));
            }
            let parts = incoming["parts"]
                .as_array_mut()
                .filter(|parts| !parts.is_empty())
                .ok_or((-32602, "message.parts must include text"))?;
            for part in parts {
                if part.get("raw").is_some() || part.get("url").is_some() {
                    return Err((-32005, "This agent supports text and JSON data parts"));
                }
                if part["text"].is_string() && part.get("data").is_none() {
                    part["kind"] = json!("text");
                } else if let Some(data) = part.get("data").cloned() {
                    if !data.is_object() && !data.is_array() {
                        return Err((
                            -32005,
                            "Structured data parts must be a JSON object or array",
                        ));
                    }
                    let encoded = serde_json::to_string(&data).unwrap_or_default();
                    part["kind"] = json!("text");
                    part["text"] = json!(encoded);
                } else {
                    return Err((-32005, "This agent supports text and JSON data parts"));
                }
            }
            incoming["role"] = json!("user");
        }
        message["method"] = json!(translated);
        Ok(())
    }

    pub(super) fn task(self, mut task: Value) -> Value {
        if self == Self::V1 {
            let fields = task.as_object_mut().expect("validated task");
            for key in ["kind", "artifactChunks", "agentId", "createdAt"] {
                fields.remove(key);
            }
            status(&mut task["status"]);
            if let Some(history) = task["history"].as_array_mut() {
                for message in history {
                    public_message(message);
                }
            }
            if let Some(artifacts) = task["artifacts"].as_array_mut() {
                for artifact in artifacts {
                    normalize_parts(artifact);
                }
            }
        }
        task
    }

    pub(super) fn submitted(self, task: Value) -> Value {
        if self == Self::V1 {
            json!({"task": self.task(task)})
        } else {
            task
        }
    }

    pub(super) fn stream_event(self, mut rpc: Value) -> Value {
        if self == Self::V1 {
            let event = &mut rpc["result"];
            match event["kind"].as_str() {
                Some("status-update") => {
                    let mut update = json!({
                        "taskId":event["taskId"], "contextId":event["contextId"], "status":event["status"],
                    });
                    status(&mut update["status"]);
                    *event = json!({"statusUpdate":update});
                }
                Some("artifact-update") => {
                    let mut artifact = event["artifact"].clone();
                    normalize_parts(&mut artifact);
                    *event = json!({"artifactUpdate":{
                        "taskId":event["taskId"], "contextId":event["contextId"], "artifact":artifact,
                        "append":event["append"], "lastChunk":event["final"],
                    }});
                }
                _ => {}
            }
        }
        rpc
    }
}

pub(super) fn base_url() -> Result<String, &'static str> {
    let configured = std::env::var("DEEPSEEK_A2A_PUBLIC_ORIGIN").unwrap_or_default();
    let configured = configured.trim();
    if configured.is_empty() {
        let port = crate::scheduler_routes::env_int_clamped("PORT", 8000, 1, 65535);
        return Ok(format!("http://127.0.0.1:{port}"));
    }
    parse_origin(configured).ok_or("DEEPSEEK_A2A_PUBLIC_ORIGIN must be an HTTP or HTTPS origin")
}

fn parse_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.host().is_some()
        && url.path() == "/"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.origin().ascii_serialization())
}

pub(super) fn submission_id(agent_id: &str, message_id: &str) -> String {
    let hash = Sha256::digest(format!("deepseek-a2a-v1\0{agent_id}\0{message_id}"));
    let hex = format!("{hash:x}");
    format!("task_{}", &hex[..24])
}

fn status(value: &mut Value) {
    let state = match value["state"].as_str() {
        Some("submitted") => "TASK_STATE_SUBMITTED",
        Some("working") => "TASK_STATE_WORKING",
        Some("completed") => "TASK_STATE_COMPLETED",
        Some("failed") => "TASK_STATE_FAILED",
        Some("canceled") => "TASK_STATE_CANCELED",
        Some("rejected") => "TASK_STATE_REJECTED",
        Some("input-required") => "TASK_STATE_INPUT_REQUIRED",
        Some("auth-required") => "TASK_STATE_AUTH_REQUIRED",
        _ => "TASK_STATE_UNSPECIFIED",
    };
    if let Some(fields) = value.as_object_mut() {
        fields.insert("state".to_owned(), json!(state));
        if let Some(message) = fields.get_mut("message") {
            public_message(message);
        }
    }
}

fn public_message(message: &mut Value) {
    if let Some(object) = message.as_object_mut() {
        object.remove("kind");
        let role = match object.get("role").and_then(Value::as_str) {
            Some("user") => "ROLE_USER",
            Some("agent") => "ROLE_AGENT",
            _ => "ROLE_UNSPECIFIED",
        };
        object.insert("role".to_owned(), json!(role));
    }
    normalize_parts(message);
}

fn normalize_parts(envelope: &mut Value) {
    if let Some(parts) = envelope["parts"].as_array_mut() {
        for part in parts {
            if let Some(fields) = part.as_object_mut() {
                fields.remove("kind");
                fields.remove("type");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_wire_preserves_message_identity_and_presents_protobuf_json() {
        let mut message = json!({
            "jsonrpc": "2.0", "id": 7, "method": "SendMessage",
            "params": {
                "message": {"role": "ROLE_USER", "messageId": "caller-id", "parts": [{"text": "Hello"}]},
                "configuration": {"returnImmediately": true},
            },
        });
        Wire::V1.translate(&mut message).unwrap();
        assert_eq!(message["method"], "message/send");
        assert_eq!(message["params"]["message"]["parts"][0]["kind"], "text");
        assert_eq!(message["params"]["message"]["messageId"], "caller-id");
        let action = submission_id("reasoner", "caller-id");
        assert_eq!(action, submission_id("reasoner", "caller-id"));
        assert_ne!(action, submission_id("researcher", "caller-id"));
        assert!(action.starts_with("task_") && action.len() == 29);

        let task = json!({
            "id": action, "contextId": "context-1", "kind": "task",
            "status": {"state": "completed", "message": {"role": "agent", "parts": [{"kind": "text", "text": "Done"}]}},
            "artifacts": [{"parts": [{"kind": "text", "text": "Done"}]}],
            "artifactChunks": [],
        });
        let public = Wire::V1.submitted(task);
        assert_eq!(public["task"]["status"]["state"], "TASK_STATE_COMPLETED");
        assert_eq!(public["task"]["status"]["message"]["role"], "ROLE_AGENT");
        assert_eq!(
            public["task"]["artifacts"][0]["parts"][0],
            json!({"text": "Done"})
        );
        assert!(public["task"].get("artifactChunks").is_none());

        let event = Wire::V1.stream_event(json!({"jsonrpc":"2.0","id":7,"result":{
            "kind":"artifact-update","taskId":"task_1","contextId":"ctx_1",
            "append":false,"final":true,"artifact":{"parts":[{"kind":"text","text":"Done"}]},
        }}));
        assert_eq!(event["id"], 7);
        assert_eq!(event["result"]["artifactUpdate"]["lastChunk"], true);
        assert_eq!(
            event["result"]["artifactUpdate"]["artifact"]["parts"][0]["text"],
            "Done"
        );
    }

    #[test]
    fn agent_card_uses_an_explicit_origin_and_version() {
        let base = parse_origin("https://agent.example:8443").unwrap();
        assert!(parse_origin("https://secret@agent.example").is_none());
        assert!(parse_origin("https://agent.example/prefix").is_none());
        let card = crate::a2a_hub::agent_card("orchestrator", &base).unwrap();
        assert_eq!(Wire::V03.card(card.clone())["protocolVersion"], "0.3.0");
        let discovery = Wire::V1.card(card);
        assert_eq!(
            discovery["supportedInterfaces"][0]["protocolVersion"],
            "1.0"
        );
        assert_eq!(
            discovery["supportedInterfaces"][0]["url"],
            "https://agent.example:8443/a2a/agents/orchestrator"
        );
        assert!(discovery.get("url").is_none());
    }

    #[test]
    fn v1_wire_translates_list_tasks_extended_card_and_structured_data_parts() {
        let mut list = json!({
            "jsonrpc": "2.0",
            "id": "list-1",
            "method": "ListTasks",
            "params": {"pageSize": 10, "contextId": "ctx-alpha"},
        });
        Wire::V1.translate(&mut list).unwrap();
        assert_eq!(list["method"], "tasks/list");
        assert_eq!(list["params"]["limit"], 10);
        assert_eq!(list["params"]["contextId"], "ctx-alpha");

        let mut list_no_params = json!({"jsonrpc": "2.0", "id": "list-2", "method": "ListTasks"});
        Wire::V1.translate(&mut list_no_params).unwrap();
        assert_eq!(list_no_params["method"], "tasks/list");
        assert!(list_no_params["params"].is_object());

        let mut ext_card = json!({
            "jsonrpc": "2.0",
            "id": "card-1",
            "method": "GetExtendedAgentCard",
        });
        Wire::V1.translate(&mut ext_card).unwrap();
        assert_eq!(ext_card["method"], "agent/getAuthenticatedExtendedCard");

        let mut data_msg = json!({
            "jsonrpc": "2.0",
            "id": "data-1",
            "method": "SendMessage",
            "params": {
                "message": {
                    "role": "ROLE_USER",
                    "messageId": "msg-data-1",
                    "parts": [
                        {"text": "Analyze this JSON"},
                        {"data": {"service": "gateway", "latencyMs": 42}},
                    ],
                },
                "configuration": {"acceptedOutputModes": ["application/json", "text/plain"]},
            },
        });
        Wire::V1.translate(&mut data_msg).unwrap();
        assert_eq!(data_msg["method"], "message/send");
        assert_eq!(data_msg["params"]["message"]["parts"][1]["kind"], "text");
        let serialized_data = data_msg["params"]["message"]["parts"][1]["text"]
            .as_str()
            .unwrap();
        assert!(serialized_data.contains("\"service\":\"gateway\""));
    }
}

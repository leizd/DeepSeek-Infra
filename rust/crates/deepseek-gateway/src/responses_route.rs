//! Inbound OpenAI Responses API (`POST /v1/responses`) backed by the unified
//! native multi-provider gateway, local GGUF inference, and native DeepSeek.

use std::collections::HashMap;
use std::time::Instant;

use axum::{
    Json,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use crate::chat_telemetry::{completion_headers, provider_headers};
use crate::provider_gateway::{
    self, ProviderAttempt, ProviderCache, ProviderDispatch, ProviderModel, RouteError,
};
use crate::provider_protocol::{
    Finish, Protocol, ProviderCompletion, ProviderRequest, StreamDelta, StreamState, ToolCall,
    Usage,
};

const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 256 * 1024;

fn response_id(created: i64) -> String {
    use deepseek_policy::entropy::{Entropy, SystemEntropy};
    let suffix = SystemEntropy
        .new_file_id()
        .unwrap_or_else(|_| created.to_string());
    format!("resp_{suffix}")
}

fn bad_request(message: &'static str) -> RouteError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "type": "invalid_request_error",
                "code": "invalid_payload",
                "message": message,
            }
        })),
    )
}

fn normalize_input_content(content: &Value) -> Result<Value, &'static str> {
    if let Some(text) = content.as_str() {
        return Ok(Value::String(text.to_string()));
    }
    let parts = content
        .as_array()
        .ok_or("input item content must be a string or an array of content parts")?;
    let mut normalized = Vec::with_capacity(parts.len());
    let mut text_only = true;
    let mut combined = String::new();
    for part in parts {
        match part["type"].as_str() {
            Some("input_text" | "output_text" | "text") => {
                let text = part["text"]
                    .as_str()
                    .ok_or("input text part requires a text field")?;
                combined.push_str(text);
                normalized.push(json!({"type": "text", "text": text}));
            }
            Some("input_image" | "image_url") => {
                let url = part["image_url"]["url"]
                    .as_str()
                    .or_else(|| part["image_url"].as_str())
                    .ok_or("input_image part requires image_url")?;
                text_only = false;
                let mut image_obj = json!({"url": url});
                if let Some(detail) = part["detail"]
                    .as_str()
                    .or_else(|| part["image_url"]["detail"].as_str())
                {
                    image_obj["detail"] = json!(detail);
                }
                normalized.push(json!({"type": "image_url", "image_url": image_obj}));
            }
            _ => return Err("Unsupported input content part type"),
        }
    }
    if text_only {
        Ok(Value::String(combined))
    } else {
        Ok(Value::Array(normalized))
    }
}

pub(crate) fn translate_responses_request(raw: &Value) -> Result<Value, &'static str> {
    let Some(obj) = raw.as_object() else {
        return Err("Request body must be a JSON object");
    };
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = obj
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        messages.push(json!({"role": "system", "content": instructions}));
    }
    let input = obj.get("input").ok_or("input is required")?;
    if let Some(text) = input.as_str() {
        messages.push(json!({"role": "user", "content": text}));
    } else if let Some(items) = input.as_array() {
        for item in items {
            if !item.is_object() {
                return Err("input array entries must be objects");
            }
            match item["type"].as_str() {
                Some("function_call") => {
                    let call_id = item["call_id"]
                        .as_str()
                        .or_else(|| item["id"].as_str())
                        .filter(|id| !id.is_empty())
                        .ok_or("function_call input requires call_id")?;
                    let name = item["name"]
                        .as_str()
                        .filter(|n| !n.is_empty())
                        .ok_or("function_call input requires name")?;
                    let arguments = match &item["arguments"] {
                        Value::String(s) => s.clone(),
                        Value::Object(_) => item["arguments"].to_string(),
                        _ => "{}".to_string(),
                    };
                    let wire = json!({
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments},
                    });
                    if let Some(last) = messages
                        .last_mut()
                        .filter(|msg| msg["role"] == "assistant" && msg["tool_calls"].is_array())
                    {
                        last["tool_calls"].as_array_mut().unwrap().push(wire);
                    } else {
                        messages.push(json!({
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [wire],
                        }));
                    }
                }
                Some("function_call_output") => {
                    let call_id = item["call_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .ok_or("function_call_output requires call_id")?;
                    let output = match &item["output"] {
                        Value::String(text) => text.clone(),
                        other if !other.is_null() => other.to_string(),
                        _ => String::new(),
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": output,
                    }));
                }
                Some("message") | None => {
                    let role = item["role"]
                        .as_str()
                        .ok_or("input message item requires a role")?;
                    let content = normalize_input_content(&item["content"])?;
                    messages.push(json!({"role": role, "content": content}));
                }
                Some("reasoning") => {}
                Some(_) => return Err("Unsupported input item type"),
            }
        }
    } else {
        return Err("input must be a string or an array of input items");
    }

    let mut translated = Map::new();
    if let Some(model) = obj.get("model").filter(|v| !v.is_null()) {
        translated.insert("model".into(), model.clone());
    }
    translated.insert("messages".into(), Value::Array(messages));
    if let Some(stream) = obj.get("stream").filter(|v| !v.is_null()) {
        translated.insert("stream".into(), stream.clone());
    }
    if let Some(max_output) = obj
        .get("max_output_tokens")
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("max_tokens").filter(|v| !v.is_null()))
    {
        translated.insert("max_completion_tokens".into(), max_output.clone());
    }
    if let Some(tools) = obj.get("tools").filter(|v| !v.is_null()) {
        let parsed = crate::provider_protocol::parse_tools(Some(tools))?;
        if !parsed.is_empty() {
            translated.insert(
                "tools".into(),
                Value::Array(
                    parsed
                        .iter()
                        .map(crate::provider_protocol::FunctionTool::chat_wire)
                        .collect(),
                ),
            );
        }
    }
    if let Some(choice) = obj.get("tool_choice").filter(|v| !v.is_null()) {
        if let Some(parsed) = crate::provider_protocol::parse_tool_choice(Some(choice))? {
            translated.insert("tool_choice".into(), parsed.chat_wire());
        }
    }
    if let Some(format) = obj
        .get("text")
        .and_then(|t| t.get("format"))
        .filter(|v| !v.is_null())
    {
        if let Some(parsed) = crate::provider_protocol::parse_response_format(Some(format))? {
            translated.insert("response_format".into(), parsed.chat_wire());
        }
    }
    for key in [
        "temperature",
        "top_p",
        "stop",
        "privacy",
        "maxEstimatedCostUsd",
        "routingPriority",
        "localRagEnabled",
        "projectId",
        "activeProjectId",
        "memoryScope",
        "semanticCacheEnabled",
        "context_summary",
        "contextSummary",
        "fallbackModels",
    ] {
        if let Some(value) = obj.get(key).filter(|v| !v.is_null()) {
            translated.insert(key.into(), value.clone());
        }
    }
    Ok(Value::Object(translated))
}

fn responses_status(finish: Finish) -> (&'static str, Option<Value>) {
    match finish {
        Finish::Stop | Finish::ToolCalls => ("completed", None),
        Finish::Length => ("incomplete", Some(json!({"reason": "max_output_tokens"}))),
    }
}

pub(crate) fn build_responses_object(
    id: &str,
    created: i64,
    model: &str,
    completion: &ProviderCompletion,
) -> Value {
    let (status, incomplete_details) = responses_status(completion.finish);
    let mut output: Vec<Value> = Vec::new();
    if !completion.reasoning.is_empty() {
        output.push(json!({
            "id": format!("rs_{id}"),
            "type": "reasoning",
            "status": "completed",
            "summary": [{"type": "summary_text", "text": completion.reasoning}],
        }));
    }
    if !completion.content.is_empty() || completion.tool_calls.is_empty() {
        output.push(json!({
            "id": format!("msg_{id}"),
            "type": "message",
            "status": status,
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": completion.content,
                "annotations": [],
            }],
        }));
    }
    for (idx, call) in completion.tool_calls.iter().enumerate() {
        output.push(json!({
            "id": format!("fc_{id}_{idx}"),
            "type": "function_call",
            "status": "completed",
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments,
        }));
    }
    let mut doc = json!({
        "id": id,
        "object": "response",
        "created_at": created,
        "status": status,
        "model": model,
        "output": output,
        "output_text": completion.content,
        "usage": completion.usage.responses_wire(),
    });
    if let Some(details) = incomplete_details {
        doc["incomplete_details"] = details;
    }
    doc
}

fn responses_sse_event(event_type: &str, payload: &Value) -> Vec<u8> {
    format!("event: {event_type}\ndata: {payload}\n\n").into_bytes()
}

fn responses_sse_headers(body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response()
}

fn cached_responses_stream(
    id: String,
    created: i64,
    model: String,
    content: String,
    reasoning: String,
) -> Response {
    let completion = ProviderCompletion {
        content: content.clone(),
        reasoning,
        tool_calls: Vec::new(),
        finish: Finish::Stop,
        usage: Usage::default(),
    };
    let final_doc = build_responses_object(&id, created, &model, &completion);
    let msg_id = format!("msg_{id}");
    let mut out = Vec::new();
    out.extend(responses_sse_event(
        "response.created",
        &json!({"type": "response.created", "response": {"id": id, "object": "response", "created_at": created, "status": "in_progress", "model": model, "output": []}}),
    ));
    out.extend(responses_sse_event(
        "response.output_item.added",
        &json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": msg_id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
    ));
    out.extend(responses_sse_event(
        "response.content_part.added",
        &json!({"type": "response.content_part.added", "item_id": msg_id, "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
    ));
    if !content.is_empty() {
        out.extend(responses_sse_event(
            "response.output_text.delta",
            &json!({"type": "response.output_text.delta", "item_id": msg_id, "output_index": 0, "content_index": 0, "delta": content}),
        ));
    }
    out.extend(responses_sse_event(
        "response.output_text.done",
        &json!({"type": "response.output_text.done", "item_id": msg_id, "output_index": 0, "content_index": 0, "text": content}),
    ));
    out.extend(responses_sse_event(
        "response.completed",
        &json!({"type": "response.completed", "response": final_doc}),
    ));
    responses_sse_headers(Body::from(out))
}

#[allow(clippy::too_many_arguments)]
fn provider_responses_stream(
    response: reqwest::Response,
    model: ProviderModel,
    _input: ProviderRequest,
    attempt: ProviderAttempt,
    id: String,
    created: i64,
    started: Instant,
    cache: ProviderCache,
) -> Response {
    let body = async_stream::stream! {
        let bytes = crate::native_llama::bounded_body(response, MAX_RESPONSE_BODY_BYTES);
        futures_util::pin_mut!(bytes);
        let mut decoder = StreamState::default();
        let mut pending = Vec::new();
        let mut data = String::new();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut tool_index_map: HashMap<usize, usize> = HashMap::new();
        let mut message_opened = false;
        let mut bad_stream = false;
        let msg_id = format!("msg_{id}");

        yield Ok::<Bytes, std::io::Error>(Bytes::from(responses_sse_event(
            "response.created",
            &json!({
                "type": "response.created",
                "response": {
                    "id": id,
                    "object": "response",
                    "created_at": created,
                    "status": "in_progress",
                    "model": model.id,
                    "output": [],
                }
            }),
        )));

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
                    if data.len() > MAX_SSE_EVENT_BYTES {
                        bad_stream = true;
                        break 'read;
                    }
                } else if line.is_empty() && !data.is_empty() {
                    match decoder.apply(model.protocol, &data) {
                        Ok(deltas) => {
                            for delta in deltas {
                                match delta {
                                    StreamDelta::Text(text) => {
                                        if !message_opened {
                                            message_opened = true;
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.output_item.added",
                                                &json!({
                                                    "type": "response.output_item.added",
                                                    "output_index": 0,
                                                    "item": {"id": msg_id, "type": "message", "status": "in_progress", "role": "assistant", "content": []},
                                                }),
                                            )));
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.content_part.added",
                                                &json!({
                                                    "type": "response.content_part.added",
                                                    "item_id": msg_id,
                                                    "output_index": 0,
                                                    "content_index": 0,
                                                    "part": {"type": "output_text", "text": "", "annotations": []},
                                                }),
                                            )));
                                        }
                                        content.push_str(&text);
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.output_text.delta",
                                            &json!({
                                                "type": "response.output_text.delta",
                                                "item_id": msg_id,
                                                "output_index": 0,
                                                "content_index": 0,
                                                "delta": text,
                                            }),
                                        )));
                                    }
                                    StreamDelta::Reasoning(text) => {
                                        reasoning.push_str(&text);
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.reasoning_summary_text.delta",
                                            &json!({
                                                "type": "response.reasoning_summary_text.delta",
                                                "item_id": format!("rs_{id}"),
                                                "delta": text,
                                            }),
                                        )));
                                    }
                                    StreamDelta::ToolCallStart { index, id: call_id, name } => {
                                        let pos = tool_calls.len();
                                        tool_index_map.insert(index, pos);
                                        tool_calls.push(ToolCall {
                                            id: call_id.clone(),
                                            name: name.clone(),
                                            arguments: String::new(),
                                        });
                                        let item_id = format!("fc_{id}_{pos}");
                                        let output_index = pos + usize::from(message_opened);
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.output_item.added",
                                            &json!({
                                                "type": "response.output_item.added",
                                                "output_index": output_index,
                                                "item": {
                                                    "id": item_id,
                                                    "type": "function_call",
                                                    "status": "in_progress",
                                                    "call_id": call_id,
                                                    "name": name,
                                                    "arguments": "",
                                                },
                                            }),
                                        )));
                                    }
                                    StreamDelta::ToolCallArgsDelta { index, arguments } => {
                                        if let Some(&pos) = tool_index_map.get(&index) {
                                            tool_calls[pos].arguments.push_str(&arguments);
                                            let item_id = format!("fc_{id}_{pos}");
                                            let output_index = pos + usize::from(message_opened);
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.function_call_arguments.delta",
                                                &json!({
                                                    "type": "response.function_call_arguments.delta",
                                                    "item_id": item_id,
                                                    "output_index": output_index,
                                                    "delta": arguments,
                                                }),
                                            )));
                                        }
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
            if pending.len().saturating_add(data.len()) > MAX_SSE_EVENT_BYTES {
                bad_stream = true;
                break;
            }
        }
        let completed = !bad_stream
            && (!content.is_empty() || !tool_calls.is_empty())
            && (decoder.complete
                || (model.protocol == Protocol::GenerateContent
                    && decoder.finish.is_some()
                    && pending.is_empty()
                    && data.is_empty()));
        attempt.settle(completed.then(|| started.elapsed()));
        if completed {
            let finish = decoder.finish.unwrap_or(Finish::Stop);
            if message_opened {
                yield Ok(Bytes::from(responses_sse_event(
                    "response.output_text.done",
                    &json!({
                        "type": "response.output_text.done",
                        "item_id": msg_id,
                        "output_index": 0,
                        "content_index": 0,
                        "text": content,
                    }),
                )));
            }
            let cacheable = cache.eligible && finish == Finish::Stop && tool_calls.is_empty();
            let completion = ProviderCompletion {
                content: content.clone(),
                reasoning,
                tool_calls,
                finish,
                usage: decoder.usage,
            };
            provider_gateway::record_provider_completion(
                cache,
                &model.id,
                decoder.usage,
                cacheable.then_some(content),
                false,
            )
            .await;
            let final_doc = build_responses_object(&id, created, &model.id, &completion);
            let terminal_event = if finish == Finish::Length {
                "response.incomplete"
            } else {
                "response.completed"
            };
            yield Ok(Bytes::from(responses_sse_event(
                terminal_event,
                &json!({"type": terminal_event, "response": final_doc}),
            )));
        } else {
            let error = "The model provider stream ended without a completion";
            cache.trace.record(Value::Null, false, error.into()).await;
            yield Ok(Bytes::from(responses_sse_event(
                "response.failed",
                &json!({
                    "type": "response.failed",
                    "response": {
                        "id": id,
                        "object": "response",
                        "status": "failed",
                        "error": {"code": "PROVIDER_UNAVAILABLE", "message": error},
                    }
                }),
            )));
        }
    };
    responses_sse_headers(Body::from_stream(body))
}

fn chat_completion_json_to_responses(
    chat_json: &Value,
    created: i64,
) -> Result<Value, &'static str> {
    let model = chat_json["model"].as_str().unwrap_or("deepseek-v4-pro");
    let completion = Protocol::ChatCompletions.completion(chat_json)?;
    let id = response_id(created);
    Ok(build_responses_object(&id, created, model, &completion))
}

fn translate_chat_sse_to_responses_sse(
    chat_response: Response,
    fallback_model: String,
    created: i64,
) -> Response {
    let headers = chat_response.headers().clone();
    let id = response_id(created);
    let msg_id = format!("msg_{id}");
    let mut incoming = chat_response.into_body().into_data_stream();
    let stream = async_stream::stream! {
        let mut decoder = StreamState::default();
        let mut pending = Vec::new();
        let mut data = String::new();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut tool_index_map: HashMap<usize, usize> = HashMap::new();
        let mut model = fallback_model;
        let mut message_opened = false;
        let mut bad_stream = false;

        yield Ok::<Bytes, std::io::Error>(Bytes::from(responses_sse_event(
            "response.created",
            &json!({
                "type": "response.created",
                "response": {"id": id, "object": "response", "created_at": created, "status": "in_progress", "model": model, "output": []},
            }),
        )));

        'read: while let Some(chunk) = incoming.next().await {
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
                    if data.len() > MAX_SSE_EVENT_BYTES {
                        bad_stream = true;
                        break 'read;
                    }
                } else if line.is_empty() && !data.is_empty() {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&data) {
                        if let Some(m) = parsed["model"].as_str().filter(|s| !s.is_empty()) {
                            model = m.to_string();
                        }
                    }
                    match decoder.apply(Protocol::ChatCompletions, &data) {
                        Ok(deltas) => {
                            for delta in deltas {
                                match delta {
                                    StreamDelta::Text(text) => {
                                        if !message_opened {
                                            message_opened = true;
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.output_item.added",
                                                &json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": msg_id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
                                            )));
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.content_part.added",
                                                &json!({"type": "response.content_part.added", "item_id": msg_id, "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
                                            )));
                                        }
                                        content.push_str(&text);
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.output_text.delta",
                                            &json!({"type": "response.output_text.delta", "item_id": msg_id, "output_index": 0, "content_index": 0, "delta": text}),
                                        )));
                                    }
                                    StreamDelta::Reasoning(text) => {
                                        reasoning.push_str(&text);
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.reasoning_summary_text.delta",
                                            &json!({"type": "response.reasoning_summary_text.delta", "item_id": format!("rs_{id}"), "delta": text}),
                                        )));
                                    }
                                    StreamDelta::ToolCallStart { index, id: call_id, name } => {
                                        let pos = tool_calls.len();
                                        tool_index_map.insert(index, pos);
                                        tool_calls.push(ToolCall {
                                            id: call_id.clone(),
                                            name: name.clone(),
                                            arguments: String::new(),
                                        });
                                        yield Ok(Bytes::from(responses_sse_event(
                                            "response.output_item.added",
                                            &json!({"type": "response.output_item.added", "output_index": pos + usize::from(message_opened), "item": {"id": format!("fc_{id}_{pos}"), "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": ""}}),
                                        )));
                                    }
                                    StreamDelta::ToolCallArgsDelta { index, arguments } => {
                                        if let Some(&pos) = tool_index_map.get(&index) {
                                            tool_calls[pos].arguments.push_str(&arguments);
                                            yield Ok(Bytes::from(responses_sse_event(
                                                "response.function_call_arguments.delta",
                                                &json!({"type": "response.function_call_arguments.delta", "item_id": format!("fc_{id}_{pos}"), "output_index": pos + usize::from(message_opened), "delta": arguments}),
                                            )));
                                        }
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
            if pending.len().saturating_add(data.len()) > MAX_SSE_EVENT_BYTES {
                bad_stream = true;
                break;
            }
        }
        if !bad_stream && (!content.is_empty() || !tool_calls.is_empty()) {
            let finish = decoder.finish.unwrap_or(Finish::Stop);
            if message_opened {
                yield Ok(Bytes::from(responses_sse_event(
                    "response.output_text.done",
                    &json!({"type": "response.output_text.done", "item_id": msg_id, "output_index": 0, "content_index": 0, "text": content}),
                )));
            }
            let completion = ProviderCompletion {
                content,
                reasoning,
                tool_calls,
                finish,
                usage: decoder.usage,
            };
            let final_doc = build_responses_object(&id, created, &model, &completion);
            let terminal = if finish == Finish::Length {
                "response.incomplete"
            } else {
                "response.completed"
            };
            yield Ok(Bytes::from(responses_sse_event(
                terminal,
                &json!({"type": terminal, "response": final_doc}),
            )));
        } else {
            yield Ok(Bytes::from(responses_sse_event(
                "response.failed",
                &json!({"type": "response.failed", "response": {"id": id, "object": "response", "status": "failed", "error": {"code": "UPSTREAM_STREAM_ERROR", "message": "Upstream stream failed"}}}),
            )));
        }
    };
    let mut out = responses_sse_headers(Body::from_stream(stream));
    copy_telemetry_headers(&headers, out.headers_mut());
    out
}

fn copy_telemetry_headers(from: &HeaderMap, to: &mut HeaderMap) {
    for key in [
        "x-deepseek-trace-id",
        "x-deepseek-semantic-cache",
        "x-deepseek-provider-used",
        "x-deepseek-failover-count",
        "x-deepseek-context-dropped-messages",
    ] {
        if let Some(value) = from.get(key) {
            to.insert(key, value.clone());
        }
    }
}

pub(crate) async fn post(headers: HeaderMap, body: Bytes) -> Result<Response, RouteError> {
    let raw: Value =
        serde_json::from_slice(&body).map_err(|_| bad_request("request must be valid JSON"))?;
    let translated = translate_responses_request(&raw).map_err(bad_request)?;
    let streaming = translated["stream"] == true;
    let created = crate::now_unix_seconds();

    let has_llama_fallback = translated["fallbackModels"].as_array().is_some_and(|list| {
        list.iter()
            .any(|item| item.as_str().is_some_and(|id| id.starts_with("llama/")))
    });

    // Fast path for explicitly configured external providers (no double framing).
    if provider_gateway::recognizes(translated.get("model"))
        && translated["model"] != provider_gateway::AUTO_MODEL
        && !has_llama_fallback
    {
        return match provider_gateway::execute_with_auto_or_failover(&translated).await? {
            ProviderDispatch::CacheHit {
                model_id,
                hit,
                trace,
                failover_count,
            } => {
                let id = response_id(created);
                let resp = if streaming {
                    cached_responses_stream(id, created, hit.model, hit.content, hit.reasoning)
                } else {
                    let completion = ProviderCompletion {
                        content: hit.content,
                        reasoning: hit.reasoning,
                        tool_calls: Vec::new(),
                        finish: Finish::Stop,
                        usage: Usage::default(),
                    };
                    Json(build_responses_object(
                        &id,
                        created,
                        &hit.model,
                        &completion,
                    ))
                    .into_response()
                };
                Ok(provider_headers(
                    completion_headers(resp, trace, Some(true), 0),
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
                let id = response_id(created);
                let doc = build_responses_object(&id, created, &model_id, &completion);
                Ok(provider_headers(
                    completion_headers(Json(doc).into_response(), trace, cache_miss, 0),
                    &model_id,
                    failover_count,
                ))
            }
            ProviderDispatch::Streaming(stream) => {
                let model_id = stream.model.id.clone();
                let trace = stream.cache.trace.id();
                let id = response_id(created);
                let cache_miss = stream.cache_miss;
                let failover_count = stream.failover_count;
                let resp = provider_responses_stream(
                    stream.response,
                    stream.model,
                    stream.input,
                    stream.attempt,
                    id,
                    created,
                    stream.started,
                    stream.cache,
                );
                Ok(provider_headers(
                    completion_headers(resp, trace, cache_miss, 0),
                    &model_id,
                    failover_count,
                ))
            }
        };
    }

    // Unified delegation for `route/auto`, `llama/*`, and native `deepseek-*` models:
    // preserves full local RAG, edge failover, tool loops, semantic cache, budget, and tracing.
    let model_hint = translated["model"]
        .as_str()
        .unwrap_or("deepseek-v4-pro")
        .to_string();
    let chat_bytes = Bytes::from(translated.to_string());
    let chat_response = crate::chat_completions(headers, chat_bytes).await?;
    if !chat_response.status().is_success() {
        return Ok(chat_response);
    }
    if streaming {
        return Ok(translate_chat_sse_to_responses_sse(
            chat_response,
            model_hint,
            created,
        ));
    }
    let resp_headers = chat_response.headers().clone();
    let bytes = axum::body::to_bytes(chat_response.into_body(), MAX_RESPONSE_BODY_BYTES)
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"type": "upstream_error", "code": "UPSTREAM_MALFORMED", "message": "Failed to read completion body"}})),
            )
        })?;
    let chat_json: Value = serde_json::from_slice(&bytes).map_err(|_| {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"type": "upstream_error", "code": "UPSTREAM_MALFORMED", "message": "Invalid completion JSON"}})),
        )
    })?;
    let doc = chat_completion_json_to_responses(&chat_json, created).map_err(|message| {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"type": "upstream_error", "code": "UPSTREAM_MALFORMED", "message": message}})),
        )
    })?;
    let mut out = Json(doc).into_response();
    copy_telemetry_headers(&resp_headers, out.headers_mut());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_string_and_multimodal_tool_responses_inputs() {
        let simple = translate_responses_request(&json!({
            "model": "openai/gpt-5",
            "instructions": "Be terse.",
            "input": "Hello",
            "max_output_tokens": 64,
            "text": {"format": {"type": "json_object"}},
        }))
        .unwrap();
        assert_eq!(simple["messages"][0]["role"], "system");
        assert_eq!(
            simple["messages"][1],
            json!({"role": "user", "content": "Hello"})
        );
        assert_eq!(simple["max_completion_tokens"], 64);
        assert_eq!(simple["response_format"]["type"], "json_object");

        let rich = translate_responses_request(&json!({
            "model": "anthropic/claude-sonnet",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Look"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Paris\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{\"temp\":20}"
                }
            ]
        }))
        .unwrap();
        assert_eq!(rich["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(rich["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(rich["messages"][2]["role"], "tool");
        assert_eq!(rich["messages"][2]["tool_call_id"], "call_1");
    }

    #[test]
    fn builds_responses_object_with_reasoning_text_and_function_calls() {
        let comp = ProviderCompletion {
            content: "Checking now.".into(),
            reasoning: "Need city weather".into(),
            tool_calls: vec![ToolCall {
                id: "call_w".into(),
                name: "get_weather".into(),
                arguments: "{\"city\":\"Paris\"}".into(),
            }],
            finish: Finish::ToolCalls,
            usage: Usage {
                input: 11,
                output: 7,
                ..Usage::default()
            },
        };
        let doc = build_responses_object("resp_test", 1_700_000_000, "openai/gpt-5", &comp);
        assert_eq!(doc["object"], "response");
        assert_eq!(doc["status"], "completed");
        assert_eq!(doc["output_text"], "Checking now.");
        assert_eq!(doc["output"][0]["type"], "reasoning");
        assert_eq!(doc["output"][1]["type"], "message");
        assert_eq!(doc["output"][2]["type"], "function_call");
        assert_eq!(doc["output"][2]["call_id"], "call_w");
        assert_eq!(doc["usage"]["input_tokens"], 11);
        assert_eq!(doc["usage"]["output_tokens"], 7);
        assert_eq!(doc["usage"]["total_tokens"], 18);
    }
}

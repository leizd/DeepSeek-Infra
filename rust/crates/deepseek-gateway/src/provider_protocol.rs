//! Multimodal, tool-calling, structured-output, and usage translation for native
//! gateway provider requests across OpenAI Responses, Anthropic Messages, Gemini
//! GenerateContent, and OpenAI-compatible Chat Completions (DeepSeek / vLLM / Ollama).

use std::collections::HashMap;

use serde_json::{Map, Value, json};

const MAX_TOOLS: usize = 64;
const MAX_STOP_SEQUENCES: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Protocol {
    Responses,
    Messages,
    GenerateContent,
    ChatCompletions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Finish {
    Stop,
    Length,
    ToolCalls,
}

impl Finish {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

impl ToolCall {
    pub(crate) fn openai_wire(&self) -> Value {
        json!({
            "id": self.id,
            "type": "function",
            "function": {
                "name": self.name,
                "arguments": self.arguments,
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FunctionTool {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) parameters: Value,
    pub(crate) strict: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ToolChoice {
    None,
    Auto,
    Required,
    Function(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        description: Option<String>,
        schema: Value,
        strict: Option<bool>,
    },
}

impl FunctionTool {
    pub(crate) fn chat_wire(&self) -> Value {
        let mut func = json!({
            "name": self.name,
            "parameters": self.parameters,
        });
        if let Some(desc) = &self.description {
            func["description"] = json!(desc);
        }
        if let Some(strict) = self.strict {
            func["strict"] = json!(strict);
        }
        json!({"type": "function", "function": func})
    }
}

impl ToolChoice {
    pub(crate) fn chat_wire(&self) -> Value {
        match self {
            Self::None => json!("none"),
            Self::Auto => json!("auto"),
            Self::Required => json!("required"),
            Self::Function(name) => json!({"type": "function", "function": {"name": name}}),
        }
    }
}

impl ResponseFormat {
    pub(crate) fn chat_wire(&self) -> Value {
        match self {
            Self::Text => json!({"type": "text"}),
            Self::JsonObject => json!({"type": "json_object"}),
            Self::JsonSchema {
                name,
                description,
                schema,
                strict,
            } => {
                let mut spec = json!({"name": name, "schema": schema});
                if let Some(desc) = description {
                    spec["description"] = json!(desc);
                }
                if let Some(strict) = strict {
                    spec["strict"] = json!(strict);
                }
                json!({"type": "json_schema", "json_schema": spec})
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderCompletion {
    pub(crate) content: String,
    pub(crate) reasoning: String,
    pub(crate) tool_calls: Vec<ToolCall>,
    pub(crate) finish: Finish,
    pub(crate) usage: Usage,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StreamDelta {
    Text(String),
    Reasoning(String),
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        arguments: String,
    },
}

pub(crate) struct ProviderRequest {
    pub(crate) messages: Vec<Value>,
    pub(crate) stream: bool,
    pub(crate) max_tokens: u64,
    pub(crate) include_usage: bool,
    pub(crate) temperature: Option<f64>,
    pub(crate) top_p: Option<f64>,
    pub(crate) stop: Vec<String>,
    pub(crate) tools: Vec<FunctionTool>,
    pub(crate) tool_choice: Option<ToolChoice>,
    pub(crate) response_format: Option<ResponseFormat>,
    pub(crate) has_images: bool,
}

impl ProviderRequest {
    pub(crate) fn parse(body: &Value, limit: u64) -> Result<Self, &'static str> {
        if ["functions", "function_call", "logprobs", "modalities"]
            .iter()
            .any(|field| !body[*field].is_null())
            || body["n"].as_u64().is_some_and(|count| count != 1)
        {
            return Err(
                "This provider route does not support legacy function or multi-choice fields",
            );
        }
        let turns = body["messages"]
            .as_array()
            .ok_or("messages must be an array")?;
        let mut has_images = false;
        let mut messages = Vec::with_capacity(turns.len());
        for turn in turns {
            let role = match turn["role"].as_str() {
                Some("developer" | "system") => "system",
                Some(role @ ("user" | "assistant" | "tool")) => role,
                _ => return Err("A message has an unsupported role"),
            };
            if role == "tool" {
                let tool_call_id = turn["tool_call_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                    .ok_or("A tool message requires tool_call_id")?;
                let content = extract_text_content(&turn["content"])
                    .ok_or("A tool message must contain text content")?;
                let mut msg = json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content,
                });
                if let Some(name) = turn["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|name| !name.is_empty() && name.len() <= 128)
                {
                    msg["name"] = json!(name);
                }
                messages.push(msg);
                continue;
            }
            let tool_calls = if role == "assistant" {
                parse_message_tool_calls(turn.get("tool_calls"))?
            } else {
                Vec::new()
            };
            let (content, turn_has_image) =
                normalize_message_content(&turn["content"], !tool_calls.is_empty())?;
            if turn_has_image {
                if role != "user" {
                    return Err("Only user messages may contain image parts");
                }
                has_images = true;
            }
            let mut msg = json!({"role": role, "content": content});
            if !tool_calls.is_empty() {
                msg["tool_calls"] =
                    Value::Array(tool_calls.iter().map(ToolCall::openai_wire).collect());
            }
            messages.push(msg);
        }
        if !messages.iter().any(is_nonempty_user_turn) {
            return Err("A non-empty user message is required");
        }
        let messages = apply_summary(messages, body)?;
        let tools = parse_tools(body.get("tools"))?;
        let tool_choice = parse_tool_choice(body.get("tool_choice"))?;
        let response_format = parse_response_format(body.get("response_format"))?;
        let stop = parse_stop(body.get("stop"))?;
        let stream = match body.get("stream").filter(|value| !value.is_null()) {
            Some(value) => value.as_bool().ok_or("stream must be a boolean")?,
            None => false,
        };
        let max_tokens = match body
            .get("max_completion_tokens")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("max_tokens").filter(|v| !v.is_null()))
        {
            Some(value) => value
                .as_u64()
                .filter(|value| (1..=limit).contains(value))
                .ok_or("The requested output token limit is invalid")?,
            None => limit,
        };
        let parameter = |key: &str, upper: f64| {
            body.get(key)
                .filter(|v| !v.is_null())
                .map(|v| {
                    v.as_f64()
                        .filter(|n| (0.0..=upper).contains(n))
                        .ok_or("A sampling parameter is outside its supported range")
                })
                .transpose()
        };
        Ok(Self {
            messages,
            stream,
            max_tokens,
            include_usage: body["stream_options"]["include_usage"]
                .as_bool()
                .unwrap_or(false),
            temperature: parameter("temperature", 2.0)?,
            top_p: parameter("top_p", 1.0)?,
            stop,
            tools,
            tool_choice,
            response_format,
            has_images,
        })
    }

    pub(crate) fn cacheable(&self) -> bool {
        self.tools.is_empty()
            && !self.has_images
            && self.response_format.is_none()
            && self
                .messages
                .iter()
                .all(|m| m["role"] != "tool" && m.get("tool_calls").is_none())
    }

    fn separate_instructions(&self) -> (String, Vec<Value>) {
        let mut instructions = Vec::new();
        let mut turns = Vec::new();
        for message in &self.messages {
            if message["role"] == "system" {
                instructions.push(message["content"].as_str().unwrap_or_default());
            } else {
                turns.push(message.clone());
            }
        }
        (instructions.join("\n\n"), turns)
    }
}

fn is_nonempty_user_turn(turn: &Value) -> bool {
    if turn["role"] != "user" {
        return false;
    }
    if let Some(text) = turn["content"].as_str() {
        return !text.trim().is_empty();
    }
    turn["content"].as_array().is_some_and(|parts| {
        parts.iter().any(|part| {
            part["type"] == "image_url"
                || part["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        })
    })
}

fn extract_text_content(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let parts = value.as_array()?;
    let mut out = String::new();
    for part in parts {
        if part["type"] != "text" {
            return None;
        }
        out.push_str(part["text"].as_str()?);
    }
    Some(out)
}

fn valid_image_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 12 * 1024 * 1024 {
        return false;
    }
    if trimmed.starts_with("data:image/") {
        return parse_data_image_uri(trimmed).is_some();
    }
    reqwest::Url::parse(trimmed)
        .ok()
        .is_some_and(|parsed| parsed.scheme() == "https" && parsed.host().is_some())
}

pub(crate) fn parse_data_image_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.strip_suffix(";base64")?;
    if !media_type.starts_with("image/") || data.trim().is_empty() {
        return None;
    }
    Some((media_type, data.trim()))
}

fn normalize_message_content(
    value: &Value,
    allow_null: bool,
) -> Result<(Value, bool), &'static str> {
    if value.is_null() && allow_null {
        return Ok((Value::String(String::new()), false));
    }
    if let Some(text) = value.as_str() {
        return Ok((Value::String(text.to_string()), false));
    }
    let Some(parts) = value.as_array() else {
        return Err("A message must contain text or supported content parts");
    };
    let mut normalized_parts = Vec::with_capacity(parts.len());
    let mut text_only = true;
    let mut combined_text = String::new();
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                let text = part["text"]
                    .as_str()
                    .ok_or("A message has an invalid text part")?;
                combined_text.push_str(text);
                normalized_parts.push(json!({"type": "text", "text": text}));
            }
            Some("image_url") => {
                let url = part["image_url"]["url"]
                    .as_str()
                    .or_else(|| part["image_url"].as_str())
                    .ok_or("An image_url part requires a url")?;
                if !valid_image_url(url) {
                    return Err("Image parts must use an HTTPS URL or base64 data:image URI");
                }
                text_only = false;
                let mut image_obj = json!({"url": url});
                if let Some(detail) = part["image_url"]["detail"]
                    .as_str()
                    .filter(|detail| matches!(*detail, "auto" | "low" | "high"))
                {
                    image_obj["detail"] = json!(detail);
                }
                normalized_parts.push(json!({"type": "image_url", "image_url": image_obj}));
            }
            _ => return Err("A message has an unsupported content part"),
        }
    }
    if text_only {
        Ok((Value::String(combined_text), false))
    } else {
        Ok((Value::Array(normalized_parts), true))
    }
}

fn parse_message_tool_calls(value: Option<&Value>) -> Result<Vec<ToolCall>, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let calls = value
        .as_array()
        .ok_or("assistant tool_calls must be an array")?;
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        let id = call["id"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or("Each tool_call requires an id")?;
        let name = call["function"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| valid_tool_name(name))
            .ok_or("Each tool_call requires a valid function name")?;
        let arguments = match &call["function"]["arguments"] {
            Value::String(raw) => raw.clone(),
            Value::Object(_) => call["function"]["arguments"].to_string(),
            _ => "{}".to_string(),
        };
        out.push(ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments,
        });
    }
    Ok(out)
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub(crate) fn parse_tools(value: Option<&Value>) -> Result<Vec<FunctionTool>, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let tools = value.as_array().ok_or("tools must be an array")?;
    if tools.len() > MAX_TOOLS {
        return Err("Too many tools requested");
    }
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool["type"] != "function" {
            return Err("Only function tools are supported");
        }
        let spec = if tool["function"].is_object() {
            &tool["function"]
        } else {
            tool
        };
        let name = spec["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| valid_tool_name(name))
            .ok_or("Each function tool requires a valid name")?;
        let description = spec["description"]
            .as_str()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let parameters = match spec.get("parameters") {
            Some(schema) if schema.is_object() => schema.clone(),
            None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
            _ => return Err("Tool parameters must be a JSON Schema object"),
        };
        let strict = spec.get("strict").and_then(Value::as_bool);
        out.push(FunctionTool {
            name: name.to_string(),
            description,
            parameters,
            strict,
        });
    }
    Ok(out)
}

pub(crate) fn parse_tool_choice(value: Option<&Value>) -> Result<Option<ToolChoice>, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if let Some(mode) = value.as_str() {
        return match mode {
            "none" => Ok(Some(ToolChoice::None)),
            "auto" => Ok(Some(ToolChoice::Auto)),
            "required" => Ok(Some(ToolChoice::Required)),
            _ => Err("Unsupported tool_choice string"),
        };
    }
    if value.is_object() && value["type"] == "function" {
        let name = value["function"]["name"]
            .as_str()
            .or_else(|| value["name"].as_str())
            .map(str::trim)
            .filter(|name| valid_tool_name(name))
            .ok_or("tool_choice function requires a valid name")?;
        return Ok(Some(ToolChoice::Function(name.to_string())));
    }
    Err("Unsupported tool_choice value")
}

pub(crate) fn parse_response_format(
    value: Option<&Value>,
) -> Result<Option<ResponseFormat>, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if !value.is_object() {
        return Err("response_format must be an object");
    }
    match value["type"].as_str() {
        Some("text") => Ok(Some(ResponseFormat::Text)),
        Some("json_object") => Ok(Some(ResponseFormat::JsonObject)),
        Some("json_schema") => {
            let spec = if value["json_schema"].is_object() {
                &value["json_schema"]
            } else {
                value
            };
            let name = spec["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| valid_tool_name(name))
                .ok_or("response_format json_schema requires a valid name")?;
            let schema = spec
                .get("schema")
                .filter(|schema| schema.is_object())
                .cloned()
                .ok_or("response_format json_schema requires a schema object")?;
            let description = spec["description"]
                .as_str()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty());
            let strict = spec.get("strict").and_then(Value::as_bool);
            Ok(Some(ResponseFormat::JsonSchema {
                name: name.to_string(),
                description,
                schema,
                strict,
            }))
        }
        _ => Err("Unsupported response_format type"),
    }
}

fn parse_stop(value: Option<&Value>) -> Result<Vec<String>, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    if let Some(single) = value.as_str() {
        return if single.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![single.to_string()])
        };
    }
    let items = value
        .as_array()
        .ok_or("stop must be a string or an array of strings")?;
    if items.len() > MAX_STOP_SEQUENCES {
        return Err("stop supports at most 4 sequences");
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str().ok_or("stop entries must be strings")?;
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }
    Ok(out)
}

pub(crate) fn request_summary(body: &Value) -> Result<Option<&str>, &'static str> {
    let Some(value) = body
        .get("context_summary")
        .filter(|value| !value.is_null())
        .or_else(|| body.get("contextSummary").filter(|value| !value.is_null()))
    else {
        return Ok(None);
    };
    let summary = value.as_str().ok_or("context_summary must be text")?.trim();
    if summary.chars().count() > deepseek_policy::dynamic_context::CONTEXT_SUMMARY_MAX_CHARS {
        return Err("context_summary exceeds the supported length");
    }
    Ok((!summary.is_empty()).then_some(summary))
}

pub(crate) fn apply_summary(
    mut messages: Vec<Value>,
    body: &Value,
) -> Result<Vec<Value>, &'static str> {
    let Some(summary) = request_summary(body)? else {
        return Ok(messages);
    };
    let context = deepseek_policy::dynamic_context::format_context_summary_context(
        summary,
        deepseek_policy::dynamic_context::CONTEXT_SUMMARY_MAX_CHARS,
    );
    messages.insert(0, json!({"role": "system", "content": context}));
    let (_, diagnostics) = deepseek_policy::context_manager::manage_request_body(
        &json!({"messages": messages}),
        true,
        &deepseek_policy::context_manager::ContextManagerSettings::from_env(),
        &deepseek_policy::context_engine::ContextEngineSettings::default(),
    );
    // The compatibility window keeps the first system message (now the summary).
    // Apply its cut to complete turns, retaining original instructions and the last
    // non-empty user request even when it exceeds the suggested window.
    let dropped = diagnostics["droppedMessages"].as_u64().unwrap_or(0) as usize;
    if dropped > 0 {
        let latest = messages
            .iter()
            .rposition(is_nonempty_user_turn)
            .ok_or("A non-empty user message is required")?;
        let start = (dropped + 1).min(latest);
        let keep_from = (start..latest)
            .find(|&index| is_nonempty_user_turn(&messages[index]))
            .unwrap_or(latest);
        messages = messages
            .into_iter()
            .enumerate()
            .filter(|(index, message)| *index >= keep_from || message["role"] == "system")
            .map(|(_, message)| message)
            .collect();
    }
    Ok(messages)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Usage {
    pub(crate) input: i64,
    pub(crate) output: i64,
    pub(crate) total: Option<i64>,
}

impl Usage {
    fn observe(&mut self, raw: &Value, input: &str, output: &str, total: &str) {
        if let Some(value) = raw[input].as_i64().filter(|v| *v >= 0) {
            self.input = value;
        }
        if let Some(value) = raw[output].as_i64().filter(|v| *v >= 0) {
            self.output = value;
        }
        if let Some(value) = raw[total].as_i64().filter(|v| *v >= 0) {
            self.total = Some(value);
        }
    }

    fn observe_messages(&mut self, raw: &Value) {
        self.observe(raw, "input_tokens", "output_tokens", "total_tokens");
        if let Some(input) = raw["input_tokens"].as_i64().filter(|count| *count >= 0) {
            self.input = input
                .saturating_add(
                    raw["cache_creation_input_tokens"]
                        .as_i64()
                        .unwrap_or(0)
                        .max(0),
                )
                .saturating_add(raw["cache_read_input_tokens"].as_i64().unwrap_or(0).max(0));
        }
    }

    fn observe_gemini(&mut self, raw: &Value) {
        self.observe(
            raw,
            "promptTokenCount",
            "candidatesTokenCount",
            "totalTokenCount",
        );
        if let Some(output) = raw["candidatesTokenCount"]
            .as_i64()
            .filter(|count| *count >= 0)
        {
            self.output =
                output.saturating_add(raw["thoughtsTokenCount"].as_i64().unwrap_or(0).max(0));
        }
    }

    pub(crate) fn wire(self) -> Value {
        json!({
            "prompt_tokens": self.input,
            "completion_tokens": self.output,
            "total_tokens": self.total.unwrap_or_else(|| self.input.saturating_add(self.output)),
        })
    }

    pub(crate) fn responses_wire(self) -> Value {
        json!({
            "input_tokens": self.input,
            "output_tokens": self.output,
            "total_tokens": self.total.unwrap_or_else(|| self.input.saturating_add(self.output)),
        })
    }
}

fn tool_call_name_map(messages: &[Value]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for message in messages {
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                if let (Some(id), Some(name)) =
                    (call["id"].as_str(), call["function"]["name"].as_str())
                {
                    names.insert(id.to_string(), name.to_string());
                }
            }
        }
    }
    names
}

fn responses_input_items(messages: &[Value]) -> Vec<Value> {
    let mut items = Vec::with_capacity(messages.len());
    for message in messages {
        match message["role"].as_str() {
            Some("tool") => {
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": message["tool_call_id"],
                    "output": message["content"],
                }));
            }
            Some("assistant") if message["tool_calls"].is_array() => {
                if let Some(text) = message["content"].as_str().filter(|text| !text.is_empty()) {
                    items.push(json!({"role": "assistant", "content": text}));
                }
                for call in message["tool_calls"].as_array().expect("array") {
                    items.push(json!({
                        "type": "function_call",
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    }));
                }
            }
            Some(role) => {
                if let Some(parts) = message["content"].as_array() {
                    let text_kind = if role == "assistant" {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    let mapped = parts
                        .iter()
                        .filter_map(|part| match part["type"].as_str() {
                            Some("text") => Some(json!({"type": text_kind, "text": part["text"]})),
                            Some("image_url") => Some(json!({
                                "type": "input_image",
                                "image_url": part["image_url"]["url"],
                            })),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    items.push(json!({"role": role, "content": mapped}));
                } else {
                    items.push(json!({"role": role, "content": message["content"]}));
                }
            }
            None => {}
        }
    }
    items
}

fn anthropic_messages(turns: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(turns.len());
    for turn in turns {
        match turn["role"].as_str() {
            Some("tool") => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": turn["tool_call_id"],
                    "content": turn["content"],
                });
                if let Some(prev) = out
                    .last_mut()
                    .filter(|msg| msg["role"] == "user" && msg["content"].is_array())
                {
                    if let Some(arr) = prev["content"].as_array_mut() {
                        arr.push(block);
                        continue;
                    }
                }
                out.push(json!({"role": "user", "content": [block]}));
            }
            Some("assistant") if turn["tool_calls"].is_array() => {
                let mut blocks = Vec::new();
                if let Some(text) = turn["content"].as_str().filter(|text| !text.is_empty()) {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                for call in turn["tool_calls"].as_array().expect("array") {
                    let parsed_input = call["function"]["arguments"]
                        .as_str()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call["id"],
                        "name": call["function"]["name"],
                        "input": parsed_input,
                    }));
                }
                out.push(json!({"role": "assistant", "content": blocks}));
            }
            Some(role) => {
                if let Some(parts) = turn["content"].as_array() {
                    let blocks = parts
                        .iter()
                        .filter_map(|part| match part["type"].as_str() {
                            Some("text") => Some(json!({"type": "text", "text": part["text"]})),
                            Some("image_url") => {
                                let url = part["image_url"]["url"].as_str()?;
                                let source = match parse_data_image_uri(url) {
                                    Some((media_type, data)) => json!({
                                        "type": "base64",
                                        "media_type": media_type,
                                        "data": data,
                                    }),
                                    None => json!({"type": "url", "url": url}),
                                };
                                Some(json!({"type": "image", "source": source}))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    out.push(json!({"role": role, "content": blocks}));
                } else {
                    out.push(json!({"role": role, "content": turn["content"]}));
                }
            }
            None => {}
        }
    }
    out
}

fn gemini_contents(turns: &[Value], call_names: &HashMap<String, String>) -> Vec<Value> {
    let mut contents = Vec::with_capacity(turns.len());
    for turn in turns {
        match turn["role"].as_str() {
            Some("tool") => {
                let name = turn["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .or_else(|| {
                        turn["tool_call_id"]
                            .as_str()
                            .and_then(|id| call_names.get(id).map(String::as_str))
                    })
                    .unwrap_or("tool");
                let text = turn["content"].as_str().unwrap_or_default();
                let response_value = serde_json::from_str::<Value>(text)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({"content": text}));
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": name,
                            "response": response_value,
                        }
                    }]
                }));
            }
            Some("assistant") => {
                let mut parts = Vec::new();
                if let Some(text) = turn["content"].as_str().filter(|text| !text.is_empty()) {
                    parts.push(json!({"text": text}));
                }
                if let Some(calls) = turn["tool_calls"].as_array() {
                    for call in calls {
                        let args = call["function"]["arguments"]
                            .as_str()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({}));
                        parts.push(json!({
                            "functionCall": {
                                "name": call["function"]["name"],
                                "args": args,
                            }
                        }));
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({"text": ""}));
                }
                contents.push(json!({"role": "model", "parts": parts}));
            }
            Some(_) => {
                let parts = if let Some(raw_parts) = turn["content"].as_array() {
                    raw_parts
                        .iter()
                        .filter_map(|part| match part["type"].as_str() {
                            Some("text") => Some(json!({"text": part["text"]})),
                            Some("image_url") => {
                                let url = part["image_url"]["url"].as_str()?;
                                match parse_data_image_uri(url) {
                                    Some((mime_type, data)) => Some(json!({
                                        "inlineData": {"mimeType": mime_type, "data": data}
                                    })),
                                    None => Some(json!({
                                        "fileData": {"mimeType": "image/*", "fileUri": url}
                                    })),
                                }
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                } else {
                    vec![json!({"text": turn["content"]})]
                };
                contents.push(json!({"role": "user", "parts": parts}));
            }
            None => {}
        }
    }
    contents
}

impl Protocol {
    pub(crate) fn body(self, model: &str, request: &ProviderRequest) -> Value {
        let mut body = match self {
            Self::Responses => {
                let mut body = json!({
                    "model": model,
                    "input": responses_input_items(&request.messages),
                    "max_output_tokens": request.max_tokens,
                    "stream": request.stream,
                    "store": false,
                });
                if !request.tools.is_empty() {
                    body["tools"] = Value::Array(
                        request
                            .tools
                            .iter()
                            .map(|tool| {
                                let mut spec = Map::new();
                                spec.insert("type".into(), json!("function"));
                                spec.insert("name".into(), json!(tool.name));
                                if let Some(desc) = &tool.description {
                                    spec.insert("description".into(), json!(desc));
                                }
                                spec.insert("parameters".into(), tool.parameters.clone());
                                if let Some(strict) = tool.strict {
                                    spec.insert("strict".into(), json!(strict));
                                }
                                Value::Object(spec)
                            })
                            .collect(),
                    );
                }
                if let Some(choice) = &request.tool_choice {
                    body["tool_choice"] = match choice {
                        ToolChoice::None => json!("none"),
                        ToolChoice::Auto => json!("auto"),
                        ToolChoice::Required => json!("required"),
                        ToolChoice::Function(name) => json!({"type": "function", "name": name}),
                    };
                }
                if let Some(format) = &request.response_format {
                    match format {
                        ResponseFormat::Text => {}
                        ResponseFormat::JsonObject => {
                            body["text"] = json!({"format": {"type": "json_object"}});
                        }
                        ResponseFormat::JsonSchema {
                            name,
                            description,
                            schema,
                            strict,
                        } => {
                            let mut spec = json!({
                                "type": "json_schema",
                                "name": name,
                                "schema": schema,
                            });
                            if let Some(desc) = description {
                                spec["description"] = json!(desc);
                            }
                            if let Some(strict) = strict {
                                spec["strict"] = json!(strict);
                            }
                            body["text"] = json!({"format": spec});
                        }
                    }
                }
                body
            }
            Self::Messages => {
                let (mut instructions, turns) = request.separate_instructions();
                if matches!(request.response_format, Some(ResponseFormat::JsonObject)) {
                    let note = "Respond with a valid JSON object only, with no surrounding prose or markdown fences.";
                    if instructions.is_empty() {
                        instructions = note.to_string();
                    } else {
                        instructions = format!("{instructions}\n\n{note}");
                    }
                }
                let mut body = json!({
                    "model": model,
                    "messages": anthropic_messages(&turns),
                    "max_tokens": request.max_tokens,
                    "stream": request.stream,
                });
                if !instructions.is_empty() {
                    body["system"] = json!(instructions);
                }
                if !request.tools.is_empty() {
                    body["tools"] = Value::Array(
                        request
                            .tools
                            .iter()
                            .map(|tool| {
                                let mut spec = json!({
                                    "name": tool.name,
                                    "input_schema": tool.parameters,
                                });
                                if let Some(desc) = &tool.description {
                                    spec["description"] = json!(desc);
                                }
                                spec
                            })
                            .collect(),
                    );
                }
                if let Some(choice) = &request.tool_choice {
                    body["tool_choice"] = match choice {
                        ToolChoice::None => json!({"type": "none"}),
                        ToolChoice::Auto => json!({"type": "auto"}),
                        ToolChoice::Required => json!({"type": "any"}),
                        ToolChoice::Function(name) => json!({"type": "tool", "name": name}),
                    };
                }
                if let Some(ResponseFormat::JsonSchema { schema, .. }) = &request.response_format {
                    body["output_config"] = json!({
                        "format": {"type": "json_schema", "schema": schema}
                    });
                }
                if !request.stop.is_empty() {
                    body["stop_sequences"] = json!(request.stop);
                }
                body
            }
            Self::GenerateContent => {
                let (instructions, turns) = request.separate_instructions();
                let call_names = tool_call_name_map(&turns);
                let contents = gemini_contents(&turns, &call_names);
                let mut config = json!({"maxOutputTokens": request.max_tokens});
                if let Some(temperature) = request.temperature {
                    config["temperature"] = json!(temperature);
                }
                if let Some(top_p) = request.top_p {
                    config["topP"] = json!(top_p);
                }
                if !request.stop.is_empty() {
                    config["stopSequences"] = json!(request.stop);
                }
                if let Some(format) = &request.response_format {
                    match format {
                        ResponseFormat::Text => {}
                        ResponseFormat::JsonObject => {
                            config["responseMimeType"] = json!("application/json");
                        }
                        ResponseFormat::JsonSchema { schema, .. } => {
                            config["responseMimeType"] = json!("application/json");
                            config["responseJsonSchema"] = schema.clone();
                        }
                    }
                }
                let mut body = json!({"contents": contents, "generationConfig": config});
                if !instructions.is_empty() {
                    body["systemInstruction"] = json!({"parts": [{"text": instructions}]});
                }
                if !request.tools.is_empty() {
                    let decls = request
                        .tools
                        .iter()
                        .map(|tool| {
                            let mut spec = json!({
                                "name": tool.name,
                                "parameters": tool.parameters,
                            });
                            if let Some(desc) = &tool.description {
                                spec["description"] = json!(desc);
                            }
                            spec
                        })
                        .collect::<Vec<_>>();
                    body["tools"] = json!([{"functionDeclarations": decls}]);
                }
                if let Some(choice) = &request.tool_choice {
                    let cfg = match choice {
                        ToolChoice::None => json!({"mode": "NONE"}),
                        ToolChoice::Auto => json!({"mode": "AUTO"}),
                        ToolChoice::Required => json!({"mode": "ANY"}),
                        ToolChoice::Function(name) => {
                            json!({"mode": "ANY", "allowedFunctionNames": [name]})
                        }
                    };
                    body["toolConfig"] = json!({"functionCallingConfig": cfg});
                }
                return body;
            }
            Self::ChatCompletions => {
                let mut body = json!({
                    "model": model,
                    "messages": request.messages,
                    "max_tokens": request.max_tokens,
                    "stream": request.stream,
                });
                if request.stream {
                    body["stream_options"] = json!({"include_usage": true});
                }
                if !request.tools.is_empty() {
                    body["tools"] =
                        Value::Array(request.tools.iter().map(FunctionTool::chat_wire).collect());
                }
                if let Some(choice) = &request.tool_choice {
                    body["tool_choice"] = choice.chat_wire();
                }
                if let Some(format) = &request.response_format {
                    body["response_format"] = format.chat_wire();
                }
                if !request.stop.is_empty() {
                    body["stop"] = json!(request.stop);
                }
                body
            }
        };
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p {
            body["top_p"] = json!(top_p);
        }
        body
    }

    pub(crate) fn completion(self, body: &Value) -> Result<ProviderCompletion, &'static str> {
        let mut usage = Usage::default();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        let finish = match self {
            Self::Responses => {
                let output = body["output"]
                    .as_array()
                    .ok_or("Invalid Responses output")?;
                for block in output {
                    match block["type"].as_str() {
                        Some("reasoning") => {
                            if let Some(summary) = block["summary"].as_array() {
                                for item in summary {
                                    if let Some(text) = item["text"].as_str() {
                                        reasoning.push_str(text);
                                    }
                                }
                            }
                        }
                        Some("message") => {
                            content.push_str(&text_parts(&block["content"], "output_text")?);
                        }
                        Some("function_call") => {
                            let id = block["call_id"]
                                .as_str()
                                .or_else(|| block["id"].as_str())
                                .filter(|id| !id.is_empty())
                                .ok_or("Responses function_call missing call_id")?;
                            let name = block["name"]
                                .as_str()
                                .filter(|name| !name.is_empty())
                                .ok_or("Responses function_call missing name")?;
                            let arguments = match &block["arguments"] {
                                Value::String(raw) => raw.clone(),
                                Value::Object(_) => block["arguments"].to_string(),
                                _ => "{}".to_string(),
                            };
                            tool_calls.push(ToolCall {
                                id: id.to_string(),
                                name: name.to_string(),
                                arguments,
                            });
                        }
                        _ => return Err("The provider returned an unsupported output item"),
                    }
                }
                usage.observe(
                    &body["usage"],
                    "input_tokens",
                    "output_tokens",
                    "total_tokens",
                );
                let base = responses_finish(body)?;
                if !tool_calls.is_empty() && base == Finish::Stop {
                    Finish::ToolCalls
                } else {
                    base
                }
            }
            Self::Messages => {
                usage.observe_messages(&body["usage"]);
                let parts = body["content"]
                    .as_array()
                    .ok_or("The provider returned invalid content blocks")?;
                for part in parts {
                    match part["type"].as_str() {
                        Some("text") => {
                            content.push_str(
                                part["text"]
                                    .as_str()
                                    .ok_or("The provider returned an invalid text block")?,
                            );
                        }
                        Some("thinking") => {
                            if let Some(text) =
                                part["thinking"].as_str().or_else(|| part["text"].as_str())
                            {
                                reasoning.push_str(text);
                            }
                        }
                        Some("redacted_thinking") => {}
                        Some("tool_use") => {
                            let id = part["id"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .ok_or("Anthropic tool_use missing id")?;
                            let name = part["name"]
                                .as_str()
                                .filter(|name| !name.is_empty())
                                .ok_or("Anthropic tool_use missing name")?;
                            let arguments = if part["input"].is_null() {
                                "{}".to_string()
                            } else {
                                part["input"].to_string()
                            };
                            tool_calls.push(ToolCall {
                                id: id.to_string(),
                                name: name.to_string(),
                                arguments,
                            });
                        }
                        _ => return Err("The provider returned an unsupported content block"),
                    }
                }
                messages_finish(&body["stop_reason"])?
            }
            Self::GenerateContent => {
                usage.observe_gemini(&body["usageMetadata"]);
                let candidate = &body["candidates"][0];
                let (text, thought, calls) = gemini_parts(candidate, 0)?;
                content = text;
                reasoning = thought;
                tool_calls = calls;
                let base = gemini_finish(&candidate["finishReason"])?;
                if !tool_calls.is_empty() && base == Finish::Stop {
                    Finish::ToolCalls
                } else {
                    base
                }
            }
            Self::ChatCompletions => {
                usage.observe(
                    &body["usage"],
                    "prompt_tokens",
                    "completion_tokens",
                    "total_tokens",
                );
                let choice = &body["choices"][0];
                let message = &choice["message"];
                if let Some(text) = message["content"].as_str() {
                    content.push_str(text);
                }
                if let Some(text) = message["reasoning_content"]
                    .as_str()
                    .or_else(|| message["reasoning"].as_str())
                    .or_else(|| message["thinking_content"].as_str())
                    .or_else(|| message["thinking"].as_str())
                {
                    reasoning.push_str(text);
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for (idx, call) in calls.iter().enumerate() {
                        let id = call["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("call_{idx}"));
                        let name = call["function"]["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .ok_or("Provider tool_call missing function name")?;
                        let arguments = match &call["function"]["arguments"] {
                            Value::String(raw) => raw.clone(),
                            Value::Object(_) => call["function"]["arguments"].to_string(),
                            _ => "{}".to_string(),
                        };
                        tool_calls.push(ToolCall {
                            id,
                            name: name.to_string(),
                            arguments,
                        });
                    }
                }
                chat_finish(&choice["finish_reason"])?
            }
        };
        if content.is_empty() && tool_calls.is_empty() {
            Err("The provider returned no text")
        } else {
            Ok(ProviderCompletion {
                content,
                reasoning,
                tool_calls,
                finish,
                usage,
            })
        }
    }
}

#[derive(Default)]
pub(crate) struct StreamState {
    pub(crate) usage: Usage,
    pub(crate) finish: Option<Finish>,
    pub(crate) complete: bool,
    pub(crate) saw_tool_call: bool,
    next_tool_index: usize,
    responses_items: HashMap<String, usize>,
    messages_blocks: HashMap<usize, usize>,
    chat_slots: HashMap<usize, usize>,
}

impl StreamState {
    fn allocate_tool_index(&mut self) -> usize {
        let idx = self.next_tool_index;
        self.next_tool_index += 1;
        self.saw_tool_call = true;
        idx
    }

    pub(crate) fn apply(
        &mut self,
        protocol: Protocol,
        data: &str,
    ) -> Result<Vec<StreamDelta>, &'static str> {
        if protocol == Protocol::ChatCompletions && data.trim() == "[DONE]" {
            self.complete = self.finish.is_some();
            return Ok(Vec::new());
        }
        let body: Value = serde_json::from_str(data).map_err(|_| "Invalid provider stream data")?;
        if !body["error"].is_null() {
            return Err("The provider reported a stream error");
        }
        let mut deltas = Vec::new();
        match protocol {
            Protocol::Responses => match body["type"].as_str() {
                Some("response.output_text.delta") => {
                    if let Some(text) = body["delta"].as_str().filter(|t| !t.is_empty()) {
                        deltas.push(StreamDelta::Text(text.to_string()));
                    }
                }
                Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                    if let Some(text) = body["delta"].as_str().filter(|t| !t.is_empty()) {
                        deltas.push(StreamDelta::Reasoning(text.to_string()));
                    }
                }
                Some("response.output_item.added") => match body["item"]["type"].as_str() {
                    Some("message" | "reasoning") => {}
                    Some("function_call") => {
                        let item = &body["item"];
                        let item_id = item["id"]
                            .as_str()
                            .or_else(|| item["call_id"].as_str())
                            .unwrap_or_default()
                            .to_string();
                        let call_id = item["call_id"]
                            .as_str()
                            .or_else(|| item["id"].as_str())
                            .filter(|id| !id.is_empty())
                            .ok_or("Responses function_call stream missing call_id")?
                            .to_string();
                        let name = item["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .ok_or("Responses function_call stream missing name")?
                            .to_string();
                        let index = self.allocate_tool_index();
                        if !item_id.is_empty() {
                            self.responses_items.insert(item_id, index);
                        }
                        deltas.push(StreamDelta::ToolCallStart {
                            index,
                            id: call_id,
                            name,
                        });
                        if let Some(args) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                            deltas.push(StreamDelta::ToolCallArgsDelta {
                                index,
                                arguments: args.to_string(),
                            });
                        }
                    }
                    _ => return Err("The provider returned an unsupported output item"),
                },
                Some("response.function_call_arguments.delta") => {
                    if let Some(arg_delta) = body["delta"].as_str().filter(|d| !d.is_empty()) {
                        let index = body["item_id"]
                            .as_str()
                            .and_then(|id| self.responses_items.get(id).copied())
                            .unwrap_or_else(|| self.next_tool_index.saturating_sub(1));
                        deltas.push(StreamDelta::ToolCallArgsDelta {
                            index,
                            arguments: arg_delta.to_string(),
                        });
                    }
                }
                Some("response.completed" | "response.incomplete") => {
                    let reply = &body["response"];
                    self.usage.observe(
                        &reply["usage"],
                        "input_tokens",
                        "output_tokens",
                        "total_tokens",
                    );
                    let base = responses_finish(reply)?;
                    self.finish = Some(if self.saw_tool_call && base == Finish::Stop {
                        Finish::ToolCalls
                    } else {
                        base
                    });
                    self.complete = true;
                }
                Some("response.failed" | "response.refusal.delta") => {
                    return Err("The provider could not complete the request");
                }
                _ => {}
            },
            Protocol::Messages => match body["type"].as_str() {
                Some("message_start") => {
                    self.usage.observe_messages(&body["message"]["usage"]);
                }
                Some("content_block_start") => {
                    if body["content_block"]["type"] == "tool_use" {
                        let block_idx = body["index"].as_u64().unwrap_or(0) as usize;
                        let id = body["content_block"]["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .ok_or("Anthropic tool_use stream missing id")?
                            .to_string();
                        let name = body["content_block"]["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .ok_or("Anthropic tool_use stream missing name")?
                            .to_string();
                        let index = self.allocate_tool_index();
                        self.messages_blocks.insert(block_idx, index);
                        deltas.push(StreamDelta::ToolCallStart { index, id, name });
                    }
                }
                Some("content_block_delta") => match body["delta"]["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = body["delta"]["text"].as_str().filter(|t| !t.is_empty())
                        {
                            deltas.push(StreamDelta::Text(text.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) =
                            body["delta"]["thinking"].as_str().filter(|t| !t.is_empty())
                        {
                            deltas.push(StreamDelta::Reasoning(text.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = body["delta"]["partial_json"]
                            .as_str()
                            .filter(|t| !t.is_empty())
                        {
                            let block_idx = body["index"].as_u64().unwrap_or(0) as usize;
                            let index = self
                                .messages_blocks
                                .get(&block_idx)
                                .copied()
                                .unwrap_or_else(|| self.next_tool_index.saturating_sub(1));
                            deltas.push(StreamDelta::ToolCallArgsDelta {
                                index,
                                arguments: partial.to_string(),
                            });
                        }
                    }
                    _ => {}
                },
                Some("message_delta") => {
                    self.usage.observe_messages(&body["usage"]);
                    if !body["delta"]["stop_reason"].is_null() {
                        self.finish = Some(messages_finish(&body["delta"]["stop_reason"])?);
                    }
                }
                Some("message_stop") => {
                    self.complete = self.finish.is_some();
                }
                _ => {}
            },
            Protocol::GenerateContent => {
                self.usage.observe_gemini(&body["usageMetadata"]);
                let candidate = &body["candidates"][0];
                let (text, thought, calls) = gemini_parts(candidate, self.next_tool_index)?;
                if !thought.is_empty() {
                    deltas.push(StreamDelta::Reasoning(thought));
                }
                if !text.is_empty() {
                    deltas.push(StreamDelta::Text(text));
                }
                for call in calls {
                    let index = self.allocate_tool_index();
                    deltas.push(StreamDelta::ToolCallStart {
                        index,
                        id: call.id,
                        name: call.name,
                    });
                    if !call.arguments.is_empty() {
                        deltas.push(StreamDelta::ToolCallArgsDelta {
                            index,
                            arguments: call.arguments,
                        });
                    }
                }
                if !candidate["finishReason"].is_null() {
                    let base = gemini_finish(&candidate["finishReason"])?;
                    self.finish = Some(if self.saw_tool_call && base == Finish::Stop {
                        Finish::ToolCalls
                    } else {
                        base
                    });
                }
            }
            Protocol::ChatCompletions => {
                self.usage.observe(
                    &body["usage"],
                    "prompt_tokens",
                    "completion_tokens",
                    "total_tokens",
                );
                let choice = &body["choices"][0];
                if !choice["finish_reason"].is_null() {
                    self.finish = Some(chat_finish(&choice["finish_reason"])?);
                }
                let delta = &choice["delta"];
                if let Some(text) = delta["reasoning_content"]
                    .as_str()
                    .or_else(|| delta["reasoning"].as_str())
                    .or_else(|| delta["thinking_content"].as_str())
                    .or_else(|| delta["thinking"].as_str())
                    .filter(|t| !t.is_empty())
                {
                    deltas.push(StreamDelta::Reasoning(text.to_string()));
                }
                if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
                    deltas.push(StreamDelta::Text(text.to_string()));
                }
                if let Some(calls) = delta["tool_calls"].as_array() {
                    for call in calls {
                        let slot = call["index"].as_u64().unwrap_or(0) as usize;
                        let index = match self.chat_slots.get(&slot).copied() {
                            Some(existing) => existing,
                            None => {
                                let created = self.allocate_tool_index();
                                self.chat_slots.insert(slot, created);
                                let id = call["id"]
                                    .as_str()
                                    .filter(|id| !id.is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("call_{created}"));
                                let name = call["function"]["name"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_string();
                                deltas.push(StreamDelta::ToolCallStart {
                                    index: created,
                                    id,
                                    name,
                                });
                                created
                            }
                        };
                        if let Some(args) = call["function"]["arguments"]
                            .as_str()
                            .filter(|a| !a.is_empty())
                        {
                            deltas.push(StreamDelta::ToolCallArgsDelta {
                                index,
                                arguments: args.to_string(),
                            });
                        }
                    }
                }
            }
        }
        Ok(deltas)
    }
}

fn text_parts(parts: &Value, kind: &str) -> Result<String, &'static str> {
    let parts = parts
        .as_array()
        .ok_or("The provider returned invalid text parts")?;
    let mut result = String::new();
    for part in parts {
        match part["type"].as_str() {
            Some(part_kind) if part_kind == kind => {
                result.push_str(
                    part["text"]
                        .as_str()
                        .ok_or("The provider returned an invalid text part")?,
                );
            }
            Some("thinking" | "redacted_thinking") => {}
            _ => return Err("The provider returned a non-text output"),
        }
    }
    Ok(result)
}

fn gemini_parts(
    candidate: &Value,
    call_offset: usize,
) -> Result<(String, String, Vec<ToolCall>), &'static str> {
    let mut text = String::new();
    let mut thought = String::new();
    let mut calls = Vec::new();
    if let Some(parts) = candidate["content"]["parts"].as_array() {
        for part in parts {
            if let Some(fc) = part.get("functionCall").filter(|v| v.is_object()) {
                let name = fc["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .ok_or("Gemini functionCall missing name")?;
                let arguments = if fc["args"].is_null() {
                    "{}".to_string()
                } else {
                    fc["args"].to_string()
                };
                calls.push(ToolCall {
                    id: format!("call_gemini_{}", call_offset + calls.len()),
                    name: name.to_string(),
                    arguments,
                });
            } else if part["thought"] == true {
                if let Some(chunk) = part["text"].as_str() {
                    thought.push_str(chunk);
                }
            } else if let Some(chunk) = part["text"].as_str() {
                text.push_str(chunk);
            } else {
                return Err("The provider returned a non-text part");
            }
        }
    }
    Ok((text, thought, calls))
}

fn responses_finish(body: &Value) -> Result<Finish, &'static str> {
    match body["status"].as_str() {
        Some("completed") => Ok(Finish::Stop),
        Some("incomplete") if body["incomplete_details"]["reason"] == "max_output_tokens" => {
            Ok(Finish::Length)
        }
        _ => Err("The provider could not complete the request"),
    }
}

fn messages_finish(reason: &Value) -> Result<Finish, &'static str> {
    match reason.as_str() {
        Some("end_turn" | "stop_sequence") => Ok(Finish::Stop),
        Some("max_tokens") => Ok(Finish::Length),
        Some("tool_use") => Ok(Finish::ToolCalls),
        _ => Err("The provider could not complete the request"),
    }
}

fn gemini_finish(reason: &Value) -> Result<Finish, &'static str> {
    match reason.as_str() {
        Some("STOP") => Ok(Finish::Stop),
        Some("MAX_TOKENS") => Ok(Finish::Length),
        _ => Err("The provider could not complete the request"),
    }
}

fn chat_finish(reason: &Value) -> Result<Finish, &'static str> {
    match reason.as_str() {
        Some("stop") => Ok(Finish::Stop),
        Some("length") => Ok(Finish::Length),
        Some("tool_calls" | "function_call") => Ok(Finish::ToolCalls),
        _ => Err("The provider could not complete the request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_request_body() -> Value {
        json!({
            "messages": [
                {"role": "system", "content": "Be exact."},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Inspect image and check weather."},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
                    ]
                }
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Lookup weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
                    "strict": true
                }
            }],
            "tool_choice": "auto",
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "weather_report",
                    "schema": {"type": "object", "properties": {"city": {"type": "string"}}},
                    "strict": true
                }
            },
            "stop": ["END"],
            "max_tokens": 256,
            "stream": false
        })
    }

    #[test]
    fn encodes_multimodal_tools_and_structured_output_across_all_protocols() {
        let req = ProviderRequest::parse(&tool_request_body(), 4096).unwrap();
        assert!(req.has_images);
        assert!(!req.cacheable());
        assert_eq!(req.tools.len(), 1);

        let responses = Protocol::Responses.body("gpt-5", &req);
        assert_eq!(responses["tools"][0]["name"], "get_weather");
        assert_eq!(responses["text"]["format"]["type"], "json_schema");
        assert_eq!(responses["input"][1]["content"][1]["type"], "input_image");

        let messages = Protocol::Messages.body("claude-sonnet", &req);
        assert_eq!(messages["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(messages["tool_choice"]["type"], "auto");
        assert_eq!(messages["output_config"]["format"]["type"], "json_schema");
        assert_eq!(
            messages["messages"][0]["content"][1]["source"]["type"],
            "base64"
        );
        assert_eq!(messages["stop_sequences"], json!(["END"]));

        let gemini = Protocol::GenerateContent.body("gemini-2.5", &req);
        assert_eq!(
            gemini["tools"][0]["functionDeclarations"][0]["name"],
            "get_weather"
        );
        assert_eq!(
            gemini["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert!(gemini["generationConfig"]["responseJsonSchema"].is_object());
        assert_eq!(
            gemini["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        assert_eq!(gemini["generationConfig"]["stopSequences"], json!(["END"]));

        let chat = Protocol::ChatCompletions.body("qwen", &req);
        assert_eq!(chat["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(chat["response_format"]["type"], "json_schema");
        assert_eq!(chat["stop"], json!(["END"]));
    }

    #[test]
    fn decodes_tool_calls_and_reasoning_in_completion_and_streaming() {
        let resp_body = json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": [{"text": "checking weather"}]},
                {"type": "function_call", "call_id": "call_r1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
            ],
            "usage": {"input_tokens": 12, "output_tokens": 8}
        });
        let comp = Protocol::Responses.completion(&resp_body).unwrap();
        assert_eq!(comp.finish, Finish::ToolCalls);
        assert_eq!(comp.reasoning, "checking weather");
        assert_eq!(comp.tool_calls[0].id, "call_r1");
        assert_eq!(comp.tool_calls[0].name, "get_weather");

        let anth_body = json!({
            "content": [
                {"type": "thinking", "thinking": "plan"},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Tokyo"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 6}
        });
        let comp = Protocol::Messages.completion(&anth_body).unwrap();
        assert_eq!(comp.finish, Finish::ToolCalls);
        assert_eq!(comp.reasoning, "plan");
        assert_eq!(comp.tool_calls[0].id, "toolu_1");

        let gem_body = json!({
            "candidates": [{
                "content": {"parts": [
                    {"thought": true, "text": "thinking"},
                    {"functionCall": {"name": "get_weather", "args": {"city": "Rome"}}}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 4, "thoughtsTokenCount": 2}
        });
        let comp = Protocol::GenerateContent.completion(&gem_body).unwrap();
        assert_eq!(comp.finish, Finish::ToolCalls);
        assert_eq!(comp.reasoning, "thinking");
        assert_eq!(comp.tool_calls[0].name, "get_weather");

        // Streaming tool calls across Responses and Messages
        let mut state = StreamState::default();
        let d1 = state
            .apply(
                Protocol::Responses,
                &json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather"}}).to_string(),
            )
            .unwrap();
        assert_eq!(
            d1,
            vec![StreamDelta::ToolCallStart {
                index: 0,
                id: "call_1".into(),
                name: "get_weather".into()
            }]
        );
        let d2 = state
            .apply(
                Protocol::Responses,
                &json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"city\":\"Paris\"}"}).to_string(),
            )
            .unwrap();
        assert_eq!(
            d2,
            vec![StreamDelta::ToolCallArgsDelta {
                index: 0,
                arguments: "{\"city\":\"Paris\"}".into()
            }]
        );
        state
            .apply(
                Protocol::Responses,
                &json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 4, "output_tokens": 3}}}).to_string(),
            )
            .unwrap();
        assert_eq!(state.finish, Some(Finish::ToolCalls));
        assert!(state.complete);
    }

    #[test]
    fn rejects_invalid_image_url_schemes() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "image_url", "image_url": {"url": "http://169.254.169.254/secret.png"}}]
            }]
        });
        assert!(ProviderRequest::parse(&body, 1024).is_err());
    }
}

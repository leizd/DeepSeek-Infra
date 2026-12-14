//! Text and usage translation for native gateway provider requests.

use serde_json::{Value, json};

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
}

impl Finish {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
        }
    }
}

pub(crate) struct TextRequest {
    pub(crate) messages: Vec<Value>,
    pub(crate) stream: bool,
    pub(crate) max_tokens: u64,
    pub(crate) include_usage: bool,
    temperature: Option<f64>,
    top_p: Option<f64>,
}

impl TextRequest {
    pub(crate) fn parse(body: &Value, limit: u64) -> Result<Self, &'static str> {
        if body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
            || body["tools"].as_object().is_some()
            || body["tool_choice"]
                .as_str()
                .is_some_and(|choice| choice != "none")
            || body["tool_choice"].as_object().is_some()
            || [
                "functions",
                "function_call",
                "response_format",
                "stop",
                "logprobs",
                "modalities",
            ]
            .iter()
            .any(|field| !body[*field].is_null())
            || body["n"].as_u64().is_some_and(|count| count != 1)
        {
            return Err("This provider route accepts a single text completion");
        }
        let turns = body["messages"]
            .as_array()
            .ok_or("messages must be an array")?;
        let messages = turns
            .iter()
            .map(|turn| {
                let role = match turn["role"].as_str() {
                    Some("developer" | "system") => "system",
                    Some(role @ ("user" | "assistant")) => role,
                    _ => return Err("A message has an unsupported role"),
                };
                let content = if let Some(text) = turn["content"].as_str() {
                    text.to_string()
                } else if let Some(parts) = turn["content"].as_array() {
                    let text = parts
                        .iter()
                        .map(|part| {
                            if part["type"] != "text" {
                                return Err("A message has an unsupported content part");
                            }
                            part["text"]
                                .as_str()
                                .ok_or("A message has an invalid text part")
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    text.concat()
                } else {
                    return Err("A message must contain text");
                };
                Ok(json!({"role": role, "content": content}))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !messages.iter().any(|turn| {
            turn["role"] == "user"
                && turn["content"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        }) {
            return Err("A non-empty user message is required");
        }
        let messages = apply_summary(messages, body)?;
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
        })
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
        let user = |message: &Value| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        };
        let latest = messages
            .iter()
            .rposition(user)
            .ok_or("A non-empty user message is required")?;
        let start = (dropped + 1).min(latest);
        let keep_from = (start..latest)
            .find(|&index| user(&messages[index]))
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

#[derive(Clone, Copy, Default)]
pub(crate) struct Usage {
    pub(crate) input: i64,
    pub(crate) output: i64,
    total: Option<i64>,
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
}

impl Protocol {
    pub(crate) fn body(self, model: &str, request: &TextRequest) -> Value {
        let mut body = match self {
            Self::Responses => json!({
                "model": model,
                "input": request.messages,
                "max_output_tokens": request.max_tokens,
                "stream": request.stream,
                "store": false,
            }),
            Self::Messages => {
                let (instructions, messages) = request.separate_instructions();
                let mut body = json!({
                    "model": model, "messages": messages, "max_tokens": request.max_tokens,
                    "stream": request.stream,
                });
                if !instructions.is_empty() {
                    body["system"] = json!(instructions);
                }
                body
            }
            Self::GenerateContent => {
                let (instructions, messages) = request.separate_instructions();
                let contents = messages
                    .iter()
                    .map(|turn| {
                        let role = if turn["role"] == "assistant" {
                            "model"
                        } else {
                            "user"
                        };
                        json!({"role": role, "parts": [{"text": turn["content"]}]})
                    })
                    .collect::<Vec<_>>();
                let mut config = json!({"maxOutputTokens": request.max_tokens});
                if let Some(temperature) = request.temperature {
                    config["temperature"] = json!(temperature);
                }
                if let Some(top_p) = request.top_p {
                    config["topP"] = json!(top_p);
                }
                let mut body = json!({"contents": contents, "generationConfig": config});
                if !instructions.is_empty() {
                    body["systemInstruction"] = json!({"parts": [{"text": instructions}]});
                }
                return body;
            }
            Self::ChatCompletions => {
                let mut body = json!({
                    "model": model, "messages": request.messages, "max_tokens": request.max_tokens,
                    "stream": request.stream,
                });
                if request.stream {
                    body["stream_options"] = json!({"include_usage": true});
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

    pub(crate) fn completion(self, body: &Value) -> Result<(String, Finish, Usage), &'static str> {
        let mut usage = Usage::default();
        let (text, finish) = match self {
            Self::Responses => {
                let output = body["output"]
                    .as_array()
                    .ok_or("Invalid Responses output")?;
                let mut text = String::new();
                for block in output {
                    match block["type"].as_str() {
                        Some("reasoning") => {}
                        Some("message") => {
                            text.push_str(&text_parts(&block["content"], "output_text")?)
                        }
                        _ => return Err("The provider returned a non-text output"),
                    }
                }
                usage.observe(
                    &body["usage"],
                    "input_tokens",
                    "output_tokens",
                    "total_tokens",
                );
                (text, responses_finish(body)?)
            }
            Self::Messages => {
                usage.observe_messages(&body["usage"]);
                (
                    text_parts(&body["content"], "text")?,
                    messages_finish(&body["stop_reason"])?,
                )
            }
            Self::GenerateContent => {
                usage.observe_gemini(&body["usageMetadata"]);
                let candidate = &body["candidates"][0];
                (
                    gemini_text(candidate)?,
                    gemini_finish(&candidate["finishReason"])?,
                )
            }
            Self::ChatCompletions => {
                usage.observe(
                    &body["usage"],
                    "prompt_tokens",
                    "completion_tokens",
                    "total_tokens",
                );
                let choice = &body["choices"][0];
                let text = choice["message"]["content"]
                    .as_str()
                    .ok_or("The provider returned no text")?;
                if choice["message"]["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    return Err("The provider returned a tool call");
                }
                (text.to_string(), chat_finish(&choice["finish_reason"])?)
            }
        };
        if text.is_empty() {
            Err("The provider returned no text")
        } else {
            Ok((text, finish, usage))
        }
    }
}

#[derive(Default)]
pub(crate) struct StreamState {
    pub(crate) usage: Usage,
    pub(crate) finish: Option<Finish>,
    pub(crate) complete: bool,
}

impl StreamState {
    pub(crate) fn apply(
        &mut self,
        protocol: Protocol,
        data: &str,
    ) -> Result<Option<String>, &'static str> {
        if protocol == Protocol::ChatCompletions && data.trim() == "[DONE]" {
            self.complete = self.finish.is_some();
            return Ok(None);
        }
        let body: Value = serde_json::from_str(data).map_err(|_| "Invalid provider stream data")?;
        if !body["error"].is_null() {
            return Err("The provider reported a stream error");
        }
        match protocol {
            Protocol::Responses => match body["type"].as_str() {
                Some("response.output_text.delta") => Ok(body["delta"].as_str().map(str::to_owned)),
                Some("response.completed" | "response.incomplete") => {
                    let reply = &body["response"];
                    self.usage.observe(
                        &reply["usage"],
                        "input_tokens",
                        "output_tokens",
                        "total_tokens",
                    );
                    self.finish = Some(responses_finish(reply)?);
                    self.complete = true;
                    Ok(None)
                }
                Some("response.failed" | "response.refusal.delta") => {
                    Err("The provider could not complete the request")
                }
                Some("response.output_item.added")
                    if !matches!(body["item"]["type"].as_str(), Some("message" | "reasoning")) =>
                {
                    Err("The provider returned a non-text output")
                }
                _ => Ok(None),
            },
            Protocol::Messages => match body["type"].as_str() {
                Some("message_start") => {
                    self.usage.observe_messages(&body["message"]["usage"]);
                    Ok(None)
                }
                Some("content_block_delta") if body["delta"]["type"] == "text_delta" => {
                    Ok(body["delta"]["text"].as_str().map(str::to_owned))
                }
                Some("content_block_start") if body["content_block"]["type"] == "tool_use" => {
                    Err("The provider returned a tool call")
                }
                Some("message_delta") => {
                    self.usage.observe_messages(&body["usage"]);
                    if !body["delta"]["stop_reason"].is_null() {
                        self.finish = Some(messages_finish(&body["delta"]["stop_reason"])?);
                    }
                    Ok(None)
                }
                Some("message_stop") => {
                    self.complete = self.finish.is_some();
                    Ok(None)
                }
                _ => Ok(None),
            },
            Protocol::GenerateContent => {
                self.usage.observe_gemini(&body["usageMetadata"]);
                let candidate = &body["candidates"][0];
                if !candidate["finishReason"].is_null() {
                    self.finish = Some(gemini_finish(&candidate["finishReason"])?);
                }
                Ok(Some(gemini_text(candidate)?))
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
                if choice["delta"]["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    return Err("The provider returned a tool call");
                }
                Ok(choice["delta"]["content"].as_str().map(str::to_owned))
            }
        }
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

fn gemini_text(candidate: &Value) -> Result<String, &'static str> {
    let mut result = String::new();
    if let Some(parts) = candidate["content"]["parts"].as_array() {
        for part in parts {
            if part["thought"] != true {
                result.push_str(
                    part["text"]
                        .as_str()
                        .ok_or("The provider returned a non-text part")?,
                );
            }
        }
    }
    Ok(result)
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
        _ => Err("The provider could not complete the request"),
    }
}

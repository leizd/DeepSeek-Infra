//! `POST /api/compress-context` — incremental context summary generation.
//!
//! Mirrors `deepseek_infra/infra/rag/context_compressor.py:compress_context_payload`.

use std::path::Path;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::attachment_context::{
    FileContextDeps, LOCAL_RAG_EMBEDDING_DIMENSIONS, expanded_message_content, hash_text_embedding,
};
use deepseek_policy::context_taint::{ContextTaintSettings, file_context_guard_line};
use deepseek_policy::core_utils::{normalize_model_name, text_or_empty};
use deepseek_policy::dynamic_context::CONTEXT_SUMMARY_MAX_CHARS;
use deepseek_policy::file_store::FileStore;
use deepseek_policy::title::{
    CONTEXT_COMPRESS_MODEL, MODEL_ALIASES, SUPPORTED_MODELS, format_upstream_error,
};
use serde_json::{Map, Value, json};

use crate::chat_execution::{DEFAULT_UPSTREAM_TIMEOUT_SECONDS, DEFAULT_UPSTREAM_URL};
use crate::route_support;

const MAX_JSON_BODY_BYTES: i64 = 2_000_000;
const CONTEXT_COMPRESS_MAX_INPUT_CHARS: usize = 90_000;

pub fn router() -> Router {
    Router::new().route("/api/compress-context", any(dispatch))
}

fn upstream_url() -> String {
    std::env::var("DEEPSEEK_API_URL")
        .map(|value| value.trim().to_string())
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_UPSTREAM_URL.to_string())
}

fn upstream_timeout() -> Duration {
    let seconds = std::env::var("DEEPSEEK_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_SECONDS);
    Duration::from_secs(seconds)
}

fn char_take(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn resolve_compress_model(payload: &Map<String, Value>) -> String {
    let aliases: Vec<(String, String)> = MODEL_ALIASES
        .iter()
        .map(|(from, to)| ((*from).to_string(), (*to).to_string()))
        .collect();
    let requested = payload
        .get("compressionModel")
        .filter(|value| !matches!(value, Value::Null));
    let model = normalize_model_name(requested, &aliases);
    if SUPPORTED_MODELS.contains(&model.as_str()) {
        model
    } else {
        CONTEXT_COMPRESS_MODEL.to_string()
    }
}

fn serialize_messages_for_context_summary(messages: &[Value], root: &Path) -> String {
    let file_store = FileStore::new(root.join(".file-cache"), root.join(".projects"));
    let load_cached_file =
        |file_id: &str, project_id: Option<&str>| file_store.load_cached_file(file_id, project_id);
    let search_file_chunks =
        |_file_id: &str, _project_id: &str, _query: &str, _limit: usize| Vec::new();
    let embed = |text: &str| hash_text_embedding(text, LOCAL_RAG_EMBEDDING_DIMENSIONS);
    let taint = ContextTaintSettings::from_env();
    let deps = FileContextDeps {
        load_cached_file: &load_cached_file,
        search_file_chunks: &search_file_chunks,
        embed: &embed,
        guard_line: file_context_guard_line(&taint),
    };

    let mut lines = Vec::new();
    let mut used = 0_usize;
    for (idx, message) in messages.iter().enumerate() {
        let index = idx + 1;
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let expanded = expanded_message_content(message, &deps);
        let content = expanded.trim();
        if content.is_empty() {
            continue;
        }
        let role_label = if role == "user" { "用户" } else { "助手" };
        let mut block = format!("[{index}] {role_label}：\n{content}");
        let remaining = CONTEXT_COMPRESS_MAX_INPUT_CHARS.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let block_chars = block.chars().count();
        if block_chars > remaining {
            let head: String = block.chars().take(remaining).collect();
            block = format!("{}\n[后续历史因压缩输入预算不足而省略]", head.trim_end());
        }
        used += block.chars().count();
        lines.push(block);
        if used >= CONTEXT_COMPRESS_MAX_INPUT_CHARS {
            break;
        }
    }
    lines.join("\n\n")
}

fn build_compress_prompt(
    previous_summary: &str,
    system_prompt: &str,
    pins_text: &str,
    serialized: &str,
) -> String {
    let mut parts = Vec::new();
    parts.push("请把“已有压缩摘要”和“新增历史对话”合并成一份新的长期上下文摘要。".to_string());
    parts.push(
        concat!(
            "要求：\n",
            "1. 不要回答用户问题，只做上下文压缩。\n",
            "2. 已有摘要中仍然有效的信息必须保留，除非新增历史明确推翻它。\n",
            "3. 新增历史中的用户偏好、任务目标、已确认事实、关键约束、待办事项、重要结论必须保留。\n",
            "4. 保留代码项目、文件名、接口名、变量名、错误信息、技术决策等精确信息。\n",
            "5. 不要把明确事实压成模糊表述，例如不要把具体文件名改成“相关文件”。\n",
            "6. 如果有冲突，请写入“冲突/待确认”，不要擅自二选一。\n",
            "7. 不要把临时寒暄、重复内容、已解决且无后续价值的细节写入摘要。\n",
            "8. 如果有附件内容，只保留与对话目标相关的文件结论和关键片段。\n",
            "9. 用中文输出，采用固定栏目：用户偏好、项目背景、已确认决策、未完成事项、最近进展、冲突/待确认。\n",
            "10. 尽量控制在 3000 字以内。"
        )
        .to_string(),
    );
    if !system_prompt.is_empty() {
        parts.push(format!("当前助手角色提示：\n{system_prompt}"));
    }
    if !pins_text.is_empty() {
        parts.push(format!("不可丢失的上下文锚点：\n{pins_text}"));
    }
    if !previous_summary.is_empty() {
        parts.push(format!(
            "已有压缩摘要：\n{}",
            char_take(previous_summary, CONTEXT_SUMMARY_MAX_CHARS)
        ));
    }
    parts.push("新增历史对话：".to_string());
    parts.push(serialized.to_string());
    parts.join("\n\n")
}

async fn dispatch(method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if method == Method::GET || method == Method::HEAD {
        return route_support::route_not_found();
    }
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method != Method::POST {
        return route_support::method_not_allowed();
    }

    let payload = match route_support::read_json_object(&headers, &body, MAX_JSON_BODY_BYTES) {
        Ok(value) => Value::Object(value),
        Err(error) => return route_support::app_error_response(error),
    };

    let privacy = match crate::provider_gateway::requires_local(&payload) {
        Ok(local) => local,
        Err(error) => return error.into_response(),
    };
    let local_model = ["compressionModel", "model"].iter().find_map(|name| {
        payload
            .get(*name)
            .filter(|value| crate::native_llama::requests_local_model(Some(value)))
            .and_then(Value::as_str)
    });
    let local =
        privacy || local_model.is_some() || crate::edge_action_routes::forces_local(&payload);
    let api_key = if local {
        String::new()
    } else {
        let requested = text_or_empty(payload.get("apiKey"));
        if requested.trim().is_empty() {
            std::env::var("DEEPSEEK_API_KEY")
                .unwrap_or_default()
                .trim()
                .to_string()
        } else {
            requested.trim().to_string()
        }
    };
    if !local && api_key.is_empty() {
        return route_support::app_error_response(AppError {
            message: "Missing DeepSeek API Key. Set DEEPSEEK_API_KEY or enter a key in settings."
                .to_string(),
            code: codes::MISSING_API_KEY,
            status: 400,
        });
    }

    let model = if local {
        local_model
            .map(str::to_owned)
            .or_else(crate::native_llama::configured_model)
            .unwrap_or_default()
    } else {
        resolve_compress_model(payload.as_object().expect("validated object"))
    };
    let Some(messages) = payload
        .get("messages")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .cloned()
    else {
        return Json(json!({
            "summary": "",
            "compressedMessageCount": 0,
        }))
        .into_response();
    };

    let previous_summary = text_or_empty(payload.get("previousSummary"))
        .trim()
        .to_string();
    let system_prompt = text_or_empty(payload.get("systemPrompt"))
        .trim()
        .to_string();
    let pins_text = payload
        .get("contextPins")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(20)
                .map(|item| text_or_empty(Some(item)).trim().to_string())
                .filter(|item| !item.is_empty())
                .map(|item| format!("- {item}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();

    let message_count = messages.len();
    let root = crate::data_routes::workspace_root();
    let Ok(serialized) = tokio::task::spawn_blocking(move || {
        serialize_messages_for_context_summary(&messages, &root)
    })
    .await
    else {
        return route_support::app_error_response(route_support::unhandled_error());
    };

    if serialized.trim().is_empty() {
        return Json(json!({
            "summary": char_take(&previous_summary, CONTEXT_SUMMARY_MAX_CHARS),
            "compressedMessageCount": 0,
        }))
        .into_response();
    }

    let mut request_body = json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": "你是上下文压缩器。你的任务是把已有摘要和新增历史合并成高信息密度摘要，不能续写对话，不能回答用户问题。",
            },
            {
                "role": "user",
                "content": build_compress_prompt(&previous_summary, &system_prompt, &pins_text, &serialized),
            },
        ],
        "stream": false,
    });
    if local {
        request_body["temperature"] = json!(0);
        return match crate::native_llama::complete_text(&request_body).await {
            Ok(turn) => Json(json!({
                "summary": char_take(turn.content().trim(), CONTEXT_SUMMARY_MAX_CHARS),
                "compressedMessageCount": message_count,
                "usage": turn.usage,
            }))
            .into_response(),
            Err(error) => route_support::app_error_response(error),
        };
    }
    if let Some(obj) = request_body
        .as_object_mut()
        .filter(|_| model == "deepseek-v4-flash")
    {
        obj.insert("temperature".to_string(), json!(0.2));
    }

    match call_compress_upstream(&api_key, &request_body, message_count).await {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(error) => route_support::app_error_response(error),
    }
}

async fn call_compress_upstream(
    api_key: &str,
    request_body: &Value,
    message_count: usize,
) -> Result<Value, AppError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(upstream_timeout())
        .build()
        .map_err(|error| AppError {
            message: format!("Cannot reach DeepSeek API: {error}"),
            code: codes::UPSTREAM_FAILURE,
            status: 502,
        })?;
    let encoded_body =
        serde_json::to_vec(request_body).map_err(|_| route_support::unhandled_error())?;
    let response = client
        .post(upstream_url())
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(encoded_body)
        .send()
        .await
        .map_err(|error| AppError {
            message: format!("Cannot reach DeepSeek API: {error}"),
            code: if error.is_timeout() {
                codes::UPSTREAM_TIMEOUT
            } else {
                codes::UPSTREAM_FAILURE
            },
            status: 502,
        })?;

    let status = response.status();
    let raw_bytes = response.bytes().await.map_err(|_| AppError {
        message: "Cannot reach DeepSeek API".to_string(),
        code: codes::UPSTREAM_FAILURE,
        status: 502,
    })?;
    let text = String::from_utf8_lossy(&raw_bytes).to_string();
    if !status.is_success() {
        return Err(AppError {
            message: format_upstream_error(&text),
            code: codes::UPSTREAM_FAILURE,
            status: status.as_u16().min(502),
        });
    }
    let parsed: Value = serde_json::from_str(&text).map_err(|_| AppError {
        message: "DeepSeek API returned invalid JSON".to_string(),
        code: codes::UPSTREAM_FAILURE,
        status: 502,
    })?;
    let Some(first_choice) = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return Err(AppError {
            message: "DeepSeek returned no compressed context".to_string(),
            code: codes::UPSTREAM_FAILURE,
            status: 502,
        });
    };
    let content = first_choice
        .get("message")
        .and_then(Value::as_object)
        .and_then(|msg| msg.get("content"))
        .map(|val| text_or_empty(Some(val)))
        .unwrap_or_default();
    let summary = char_take(content.trim(), CONTEXT_SUMMARY_MAX_CHARS);
    let usage = parsed.get("usage").cloned().unwrap_or_else(|| json!({}));
    Ok(json!({
        "summary": summary,
        "compressedMessageCount": message_count,
        "usage": usage,
    }))
}

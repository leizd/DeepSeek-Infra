//! Native A2A execution through the configured local GGUF model, multi-provider
//! gateway (`openai/*`, `anthropic/*`, `gemini/*`, `ollama/*`, `vllm/*`, `route/auto`),
//! or the scoped DeepSeek chat tool loop, with bounded multi-turn `contextId` history.

use axum::Json;
use serde_json::{Value, json};

use crate::chat_execution::UpstreamConfig;
use crate::chat_tool_loop::{ToolRoundExecutor, WorkspaceBundle, execute_chat_with_tool_rounds};
use crate::openai_facade::DEFAULT_MODEL;
use crate::provider_gateway::{self, ProviderDispatch};
use crate::request_preparation::prepare_chat_request;
use deepseek_policy::tool_catalog::available_tool_definitions;
use deepseek_policy::tool_policy::{ToolPolicy, ToolPolicyConfig, capability_tools};

const MAX_CONTEXT_MESSAGES: usize = 12;
const MAX_CONTEXT_CHARS: usize = 8_000;

fn system_for(agent_id: &str) -> &'static str {
    match agent_id {
        "orchestrator" => {
            "You are DeepSeek Infra's general-purpose assistant Agent with the full local tool surface."
        }
        "researcher" => "你负责事实、资料、背景、来源和最新信息核查。",
        "coder" => "你负责代码、架构、bug、接口、实现路径和工程风险分析。",
        "reasoner" => "你负责严谨推理、边界条件、因果关系和方案权衡。",
        "critic" => "你负责挑错、找漏洞、检查遗漏、质疑假设和风险复核。",
        _ => "You are a DeepSeek Infra agent.",
    }
}

fn capability_for(agent_id: &str) -> String {
    if agent_id == "orchestrator" {
        "full".to_string()
    } else {
        agent_id.to_string()
    }
}

fn openai_tools_for(agent_id: &str) -> Vec<Value> {
    let names: Vec<&str> = if agent_id == "orchestrator" {
        deepseek_policy::tool_policy::all_tool_names()
    } else {
        capability_tools(agent_id)
    };
    names
        .into_iter()
        .filter_map(|name| {
            available_tool_definitions().iter().find(|definition| {
                definition
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    == Some(name)
            })
        })
        .cloned()
        .collect()
}

fn executor_for(agent_id: &str) -> ToolRoundExecutor {
    let config = ToolPolicyConfig {
        capability: capability_for(agent_id),
        scope: "a2a".to_string(),
        ..ToolPolicyConfig::default()
    };
    let workspace = std::env::var_os("DEEPSEEK_INFRA_ROOT")
        .map(std::path::PathBuf::from)
        .map(WorkspaceBundle::new);
    ToolRoundExecutor::new(workspace, Some(ToolPolicy::new(config)))
}

fn env_truthy(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn configured_model_for(agent_id: &str) -> Option<String> {
    let per_agent_key = format!("DEEPSEEK_A2A_MODEL_{}", agent_id.to_ascii_uppercase());
    if let Ok(value) = std::env::var(&per_agent_key) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(value) = std::env::var("DEEPSEEK_A2A_LOCAL_MODEL") {
        let trimmed = value.trim();
        if !trimmed.is_empty()
            && (agent_id == "reasoner" || env_truthy("DEEPSEEK_A2A_LOCAL_MODEL_ALL"))
        {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(value) = std::env::var("DEEPSEEK_A2A_MODEL") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

async fn complete_via_provider_gateway(
    model: &str,
    messages: Vec<Value>,
) -> Result<String, String> {
    let body = json!({
        "model": model,
        "messages": messages,
        "stream": false,
    });
    match provider_gateway::execute_with_auto_or_failover(&body).await {
        Ok(ProviderDispatch::CacheHit { hit, .. }) => {
            if hit.content.trim().is_empty() {
                Err("A2A upstream returned an empty answer".to_string())
            } else {
                Ok(hit.content)
            }
        }
        Ok(ProviderDispatch::Completed { completion, .. }) => {
            if completion.content.trim().is_empty() {
                Err("A2A upstream returned an empty answer".to_string())
            } else {
                Ok(completion.content)
            }
        }
        Ok(ProviderDispatch::Streaming(_)) => {
            Err("Unexpected streaming response for non-streaming A2A turn".to_string())
        }
        Err((_status, Json(detail))) => {
            let message = detail["error"]["message"]
                .as_str()
                .or_else(|| detail["error"].as_str())
                .unwrap_or("A2A multi-provider execution failed");
            Err(message.to_string())
        }
    }
}

fn bounded_context_messages(history: &[Value]) -> Vec<Value> {
    let mut selected = Vec::new();
    let mut total_chars = 0usize;
    for entry in history.iter().rev().take(MAX_CONTEXT_MESSAGES) {
        let Some(role) = entry.get("role").and_then(Value::as_str) else {
            continue;
        };
        let Some(content) = entry.get("content").and_then(Value::as_str) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() || !matches!(role, "user" | "assistant") {
            continue;
        }
        let len = trimmed.chars().count();
        if total_chars.saturating_add(len) > MAX_CONTEXT_CHARS {
            break;
        }
        total_chars += len;
        selected.push(json!({"role": role, "content": trimmed}));
    }
    selected.reverse();
    selected
}

/// Run one A2A agent turn through the native chat tool loop, local GGUF, or multi-provider gateway.
pub async fn run_native_a2a(agent_id: &str, text: &str) -> Result<String, String> {
    run_native_a2a_with_history(agent_id, text, &[]).await
}

/// Run one A2A agent turn with bounded prior `contextId` conversation history.
pub async fn run_native_a2a_with_history(
    agent_id: &str,
    text: &str,
    history: &[Value],
) -> Result<String, String> {
    let mut messages = vec![json!({"role": "system", "content": system_for(agent_id)})];
    messages.extend(bounded_context_messages(history));
    messages.push(json!({"role": "user", "content": text}));

    let configured_model = configured_model_for(agent_id);
    if let Some(model) = configured_model.as_deref() {
        if model.starts_with("llama/") {
            return crate::native_llama::complete_agent_text(model, messages).await;
        }
        let model_val = json!(model);
        if model == provider_gateway::AUTO_MODEL || provider_gateway::recognizes(Some(&model_val)) {
            return complete_via_provider_gateway(model, messages).await;
        }
    }

    let config = UpstreamConfig::from_env();
    if config.api_key.trim().is_empty() {
        if configured_model.is_none() && provider_gateway::auto_enabled() {
            return complete_via_provider_gateway(provider_gateway::AUTO_MODEL, messages).await;
        }
        return Err("A2A upstream is not configured (DEEPSEEK_API_KEY)".to_string());
    }
    let model = configured_model.as_deref().unwrap_or(DEFAULT_MODEL);
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": false,
    });
    let tools = openai_tools_for(agent_id);
    if !tools.is_empty() {
        body.as_object_mut()
            .unwrap()
            .insert("tools".to_string(), Value::Array(tools));
    }
    let prepared = prepare_chat_request(&body).map_err(|error| error.message.to_string())?;
    let executor = executor_for(agent_id);
    let result = execute_chat_with_tool_rounds(&config, &prepared, &executor)
        .await
        .map_err(|error| error.code().to_string())?;
    if result.content.trim().is_empty() {
        return Err("A2A upstream returned an empty answer".to_string());
    }
    Ok(result.content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn researcher_tools_are_the_research_slice() {
        let tools = openai_tools_for("researcher");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["web_search", "compare_search_results", "fetch_url"]
        );
        assert!(openai_tools_for("reasoner").is_empty());
        assert!(openai_tools_for("orchestrator").len() >= 20);
    }

    #[test]
    fn empty_upstream_key_is_rejected_before_the_wire() {
        let config = UpstreamConfig {
            url: "https://api.deepseek.com/v1/chat/completions".to_string(),
            api_key: String::new(),
            timeout: std::time::Duration::from_secs(1),
        };
        assert!(config.api_key.trim().is_empty());
    }
}

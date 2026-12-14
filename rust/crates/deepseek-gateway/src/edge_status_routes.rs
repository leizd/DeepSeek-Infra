//! `GET /api/edge/status`.
//!
//! The native provider's health and advertised model determine availability.
//! Historical provider fields are retained for offline compatibility fixtures.

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::python_json::value_str;
use serde_json::{Value, json};

use crate::scheduler_routes::{
    env_bool, env_float_clamped, env_int_clamped, env_int_min, python_path_str, python_resolve,
};

const PROVIDERS: [&str; 4] = ["llama_server", "llama_cpp", "mlc", "fake"];

pub fn router() -> Router {
    Router::new().route("/api/edge/status", any(dispatch))
}

async fn dispatch(method: Method, _headers: HeaderMap, _body: Bytes) -> Response {
    if method == Method::GET || method == Method::HEAD {
        return status_response(method).await;
    }
    method_not_allowed()
}

async fn status_response(method: Method) -> Response {
    let model_health = crate::native_llama::model_health().await;
    let joined = tokio::task::spawn_blocking(move || build_body(model_health)).await;
    match joined {
        Ok(_body) if method == Method::HEAD => StatusCode::OK.into_response(),
        Ok(body) => Json(body).into_response(),
        Err(_) if method == Method::HEAD => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(_) => error_response(server_error()),
    }
}

pub(crate) fn build_body(model_health: Option<(String, bool)>) -> Value {
    let (status, _) = status_for_payload(&json!({}), model_health);
    json!({"ok": true, "edgeInference": status})
}

pub(crate) fn status_for_payload(
    payload: &Value,
    model_health: Option<(String, bool)>,
) -> (Value, usize) {
    let override_provider = payload_nonempty_str(payload.get("edgeProvider"));
    let configured = configured_provider();
    let provider = if configured == "llama_server" || override_provider.is_empty() {
        configured
    } else {
        normalize_provider(&override_provider)
    };
    let allow_override = env_bool("EDGE_ALLOW_MODEL_PATH_OVERRIDE", false);
    let mut model_path = std::env::var("EDGE_MODEL_PATH")
        .unwrap_or_default()
        .trim()
        .to_string();
    let override_path = payload_trimmed_str(payload.get("edgeModelPath"));
    if !override_path.is_empty() && allow_override {
        model_path = override_path;
    }
    if provider == "llama_cpp" && !model_path.is_empty() {
        model_path = python_path_str(&python_resolve(Path::new(&model_path)));
    }
    let override_model_name = payload_nonempty_str(payload.get("edgeModelName"));
    let model_name = if !override_model_name.is_empty() {
        override_model_name
    } else {
        configured_model_name()
    };
    let enabled = env_bool("EDGE_INFERENCE_ENABLED", false);
    let provider_supported = PROVIDERS.contains(&provider.as_str());
    let dependency_available = dependency_available(&provider);
    let model_path_configured = !model_path.is_empty() || provider == "fake";
    let model_path_suffix_supported = suffix_supported(&provider, &model_path);
    let model_path_exists = path_exists(&provider, &model_path);
    let available = enabled
        && provider_supported
        && dependency_available
        && model_path_configured
        && model_path_exists;
    let default_n_ctx = env_int_clamped("EDGE_N_CTX", 4096, 512, 262_144);
    let default_n_threads = env_int_min("EDGE_N_THREADS", 0, 0);
    let default_n_gpu_layers = env_int_min("EDGE_N_GPU_LAYERS", 0, 0);
    let default_max_tokens = env_int_clamped("EDGE_MAX_TOKENS", 1024, 16, 16_384);
    let default_temperature = env_float_clamped("EDGE_TEMPERATURE", 0.7, 0.0, 2.0);
    let default_top_p = env_float_clamped("EDGE_TOP_P", 0.95, 0.05, 1.0);
    let simple_max_chars = simple_query_limit(payload);
    let edge = json!({
        "enabled": enabled,
        "provider": provider,
        "providerSupported": provider_supported,
        "available": available,
        "dependencyAvailable": dependency_available,
        "modelPathConfigured": model_path_configured,
        "modelPathExists": model_path_exists,
        "modelPathSuffixSupported": model_path_suffix_supported,
        "modelPath": model_path,
        "modelName": model_name,
        "loaded": false,
        "quantization": infer_quantization(&model_path),
        "nCtx": positive_int(payload.get("edgeNCtx"), default_n_ctx),
        "nThreads": non_negative_int(payload.get("edgeNThreads"), default_n_threads),
        "nGpuLayers": non_negative_int(payload.get("edgeNGpuLayers"), default_n_gpu_layers),
        "maxTokens": positive_int(payload.get("edgeMaxTokens"), default_max_tokens),
        "temperature": float_value(payload.get("edgeTemperature"), default_temperature),
        "topP": float_value(payload.get("edgeTopP"), default_top_p),
        "allowModelPathOverride": allow_override,
    });
    let mut edge = edge;
    if provider == "llama_server" {
        let ready = model_health.as_ref().is_some_and(|(_, ready)| *ready);
        edge["dependencyAvailable"] = json!(model_health.is_some());
        edge["available"] = json!(ready);
        edge["loaded"] = json!(ready);
        edge["modelName"] = json!(model_health.map(|(model, _)| model).unwrap_or_default());
        edge["modelPath"] = json!("");
        edge["modelPathConfigured"] = json!(false);
        edge["modelPathExists"] = json!(false);
        edge["modelPathSuffixSupported"] = json!(true);
        edge["allowModelPathOverride"] = json!(false);
        edge["quantization"] = json!("");
    }
    if let Value::Object(fields) = &mut edge {
        fields.insert(
            "suggestions".to_string(),
            Value::Array(suggestions(fields).into_iter().map(Value::String).collect()),
        );
    }
    (edge, simple_max_chars)
}

pub(crate) fn simple_query_limit(payload: &Value) -> usize {
    let default_limit = env_int_clamped("EDGE_SIMPLE_MAX_CHARS", 6000, 256, 120_000);
    positive_int(payload.get("edgeSimpleMaxChars"), default_limit) as usize
}

fn payload_nonempty_str(value: Option<&Value>) -> String {
    match value {
        Some(found) if python_truthy(found) => value_str(found),
        _ => String::new(),
    }
}

fn payload_trimmed_str(value: Option<&Value>) -> String {
    payload_nonempty_str(value).trim().to_string()
}

fn parse_payload_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(num) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|float| float as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

fn positive_int(value: Option<&Value>, default: i64) -> i64 {
    parse_payload_i64(value)
        .map(|parsed| parsed.max(1))
        .unwrap_or_else(|| default.max(1))
}

fn non_negative_int(value: Option<&Value>, default: i64) -> i64 {
    parse_payload_i64(value)
        .map(|parsed| parsed.max(0))
        .unwrap_or_else(|| default.max(0))
}

fn float_value(value: Option<&Value>, default: f64) -> f64 {
    match value {
        Some(Value::Number(num)) => num.as_f64().unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(default),
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        _ => default,
    }
}

/// Settings coerce the provider before `normalize_provider`. `dry_run` is not
/// in that set, so the route reports `llama_cpp`, not `fake`.
pub(crate) fn configured_provider() -> String {
    let inference = std::env::var("EDGE_INFERENCE_PROVIDER").unwrap_or_default();
    let fallback = std::env::var("EDGE_PROVIDER").unwrap_or_default();
    let selected = if !inference.trim().is_empty() {
        inference
    } else {
        fallback
    };
    let raw = selected.trim().to_ascii_lowercase();
    let chosen = if raw == "llama-server" {
        "llama_server".to_string()
    } else if PROVIDERS.contains(&raw.as_str()) {
        raw
    } else {
        "llama_cpp".to_string()
    };
    normalize_provider(&chosen)
}

pub(crate) fn normalize_provider(value: &str) -> String {
    let raw = value.trim().to_ascii_lowercase().replace('-', "_");
    if matches!(raw.as_str(), "llama" | "llamacpp" | "llama_cpp" | "gguf") {
        return "llama_cpp".to_string();
    }
    if matches!(raw.as_str(), "mlc" | "mlc_llm" | "mlcllm") {
        return "mlc".to_string();
    }
    if matches!(raw.as_str(), "fake" | "test" | "dry_run" | "dryrun") {
        return "fake".to_string();
    }
    raw
}

fn configured_model_name() -> String {
    let raw = std::env::var("EDGE_MODEL_NAME").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "deepseek-r1-distill-local".to_string()
    } else {
        trimmed.to_string()
    }
}

fn dependency_available(provider: &str) -> bool {
    if crate::python_is_de_authorised() && matches!(provider, "llama_cpp" | "mlc") {
        return false;
    }
    match provider {
        "llama_cpp" => python_module_available("llama_cpp"),
        "mlc" => python_module_available("mlc_llm"),
        "fake" => true,
        _ => false,
    }
}

fn suffix_supported(provider: &str, model_path: &str) -> bool {
    if provider == "llama_cpp" && !model_path.is_empty() {
        return gguf_suffix(model_path);
    }
    true
}

fn path_exists(provider: &str, model_path: &str) -> bool {
    if provider == "fake" {
        return true;
    }
    if model_path.is_empty() {
        return false;
    }
    if provider == "llama_cpp" {
        return Path::new(model_path).is_file() && gguf_suffix(model_path);
    }
    provider == "mlc"
}

fn gguf_suffix(model_path: &str) -> bool {
    Path::new(model_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
}

fn suggestions(fields: &serde_json::Map<String, Value>) -> Vec<String> {
    let enabled = fields
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let provider_supported = fields
        .get("providerSupported")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let dependency = fields
        .get("dependencyAvailable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let configured = fields
        .get("modelPathConfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let suffix_ok = fields
        .get("modelPathSuffixSupported")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let exists = fields
        .get("modelPathExists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let provider = fields
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("llama_cpp");
    let mut lines = Vec::new();
    if !enabled {
        lines.push("Set EDGE_INFERENCE_ENABLED=1 to enable local model routing.".to_string());
    }
    if !provider_supported {
        lines.push(
            "Set EDGE_INFERENCE_PROVIDER to llama_server for native local inference.".to_string(),
        );
    }
    if provider == "llama_server" {
        if enabled && !dependency {
            lines.push(
                "Set EDGE_LLAMA_BASE_URL and EDGE_MODEL_NAME for the native server.".to_string(),
            );
        } else if enabled && fields.get("available").and_then(Value::as_bool) != Some(true) {
            lines.push("Start the local llama-server with the configured model alias.".to_string());
        }
        return lines;
    }
    if enabled && provider_supported && !dependency {
        lines.push("Configure the native llama_server provider for local inference.".to_string());
    }
    if enabled && !configured {
        lines.push("Set EDGE_MODEL_PATH to a local model file.".to_string());
    }
    if enabled && !suffix_ok {
        lines.push("Use a .gguf model file with the llama_cpp provider.".to_string());
    }
    if enabled && configured && !exists {
        lines.push("Check EDGE_MODEL_PATH exists and is readable.".to_string());
    }
    lines
}

/// `(?:^|[-_.])(Q[234568](?:_[A-Z0-9]+)*)(?:[-_.]|$)`, case-insensitive.
fn infer_quantization(model_path: &str) -> String {
    let name = Path::new(model_path)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let bytes = name.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].eq_ignore_ascii_case(&b'q') {
            let before_ok = index == 0 || matches!(bytes[index - 1], b'-' | b'_' | b'.');
            if before_ok {
                if let Some(end) = quant_token_end(&bytes[index..]) {
                    let after = index + end;
                    let after_ok =
                        after == bytes.len() || matches!(bytes[after], b'-' | b'_' | b'.');
                    if after_ok {
                        return name[index..after].to_ascii_uppercase();
                    }
                }
            }
        }
        index += 1;
    }
    String::new()
}

fn quant_token_end(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || !bytes[0].eq_ignore_ascii_case(&b'q') {
        return None;
    }
    if !matches!(
        bytes[1].to_ascii_uppercase(),
        b'2' | b'3' | b'4' | b'5' | b'6' | b'8'
    ) {
        return None;
    }
    let mut end = 2;
    while end < bytes.len() && bytes[end] == b'_' {
        let mut cursor = end + 1;
        if cursor >= bytes.len() || !bytes[cursor].is_ascii_alphanumeric() {
            break;
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphanumeric() {
            cursor += 1;
        }
        end = cursor;
    }
    Some(end)
}

/// `importlib.util.find_spec(name) is not None` for a top-level module.
/// Searches the working directory, `PYTHONPATH`, and `site-packages` next to
/// `python` executables on `PATH`. It does not execute Python.
pub(crate) fn python_module_available(name: &str) -> bool {
    module_search_dirs()
        .iter()
        .any(|dir| module_in_dir(dir, name))
}

fn module_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    if let Ok(raw) = std::env::var("PYTHONPATH") {
        let separator = if cfg!(windows) { ';' } else { ':' };
        for part in raw.split(separator) {
            let part = part.trim();
            if !part.is_empty() {
                dirs.push(PathBuf::from(part));
            }
        }
    }
    dirs.extend(site_package_dirs());
    dirs
}

fn site_package_dirs() -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Some(path) = std::env::var_os("PATH") else {
        return found;
    };
    for dir in std::env::split_paths(&path) {
        for exe_name in ["python.exe", "python3.exe", "python", "python3"] {
            let exe = dir.join(exe_name);
            if !exe.is_file() {
                continue;
            }
            let Some(parent) = exe.parent() else {
                continue;
            };
            found.push(parent.join("Lib").join("site-packages"));
            found.push(parent.join("lib").join("site-packages"));
            if let Some(root) = parent.parent() {
                found.push(root.join("Lib").join("site-packages"));
                found.push(root.join("lib").join("site-packages"));
            }
        }
    }
    found
}

fn module_in_dir(dir: &Path, name: &str) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if dir.join(name).is_dir() || dir.join(format!("{name}.py")).is_file() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let prefix = format!("{}.", name.to_ascii_lowercase());
    for entry in entries.flatten() {
        let Some(text) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if text.starts_with(&prefix) && (text.ends_with(".pyd") || text.ends_with(".so")) {
            return true;
        }
    }
    false
}

fn method_not_allowed() -> Response {
    let mut response = (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({"detail": "Method Not Allowed"})),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    response
}

fn server_error() -> AppError {
    AppError {
        status: 500,
        code: codes::INTERNAL,
        message: "Server error".into(),
    }
}

fn error_response(error: AppError) -> Response {
    (
        StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"error": error.message, "code": error.code})),
    )
        .into_response()
}

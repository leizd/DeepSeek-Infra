//! Read-only `GET /api/semantic-cache/status` (`semantic_cache.status()`).
//!
//! Mirrors Python without ever creating `.semantic-cache` or `cache.sqlite3`:
//! when the database is absent or `SEMANTIC_CACHE_ENABLED=0`, counts remain 0.
//! Embedding provider and ONNX fallback errors mirror `local_rag.EmbeddingPipeline`.

use std::path::PathBuf;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use deepseek_policy::app_error::AppError;
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::python_json::value_str;
use serde_json::{Value, json};

use crate::backup_catalog_routes::open_readonly_sqlite;
use crate::edge_status_routes::python_module_available;
use crate::native_embeddings::{NativeEmbeddings, PROVIDER_NAME};
use crate::route_support;
use crate::scheduler_routes::{env_bool, env_float_clamped, env_int_clamped, python_path_str};

const DEFAULT_EMBEDDING_DIMENSIONS: i64 = 128;
const MAX_JSON_BODY_BYTES: i64 = 2_000_000;
const WRITE_NOT_OWNED: &str = "NATIVE_SEMANTIC_CACHE_WRITE_NOT_OWNED";

pub(crate) struct SemanticCacheSettings {
    pub enabled: bool,
    pub threshold: f64,
    pub ttl_seconds: i64,
    pub max_items: i64,
    pub max_prompt_chars: usize,
    pub max_response_chars: usize,
    pub min_quality: f64,
    pub cache_attachments: bool,
    pub provider: String,
    pub dimensions: i64,
    pub pipeline_error: String,
    pub cache_version: String,
    pub native_embeddings: Option<NativeEmbeddings>,
}

impl SemanticCacheSettings {
    pub(crate) fn from_env() -> Self {
        let enabled = env_bool("SEMANTIC_CACHE_ENABLED", true);
        let threshold = env_float_clamped("SEMANTIC_CACHE_THRESHOLD", 0.95, 0.5, 0.999);
        let ttl_seconds = env_int_clamped(
            "SEMANTIC_CACHE_TTL_SECONDS",
            7 * 24 * 60 * 60,
            60,
            31_536_000,
        );
        let max_items = env_int_clamped("SEMANTIC_CACHE_MAX_ITEMS", 1_000, 10, 50_000);
        let max_prompt_chars =
            env_int_clamped("SEMANTIC_CACHE_MAX_PROMPT_CHARS", 80_000, 1_000, 500_000) as usize;
        let max_response_chars =
            env_int_clamped("SEMANTIC_CACHE_MAX_RESPONSE_CHARS", 80_000, 1_000, 500_000) as usize;
        let min_quality = env_float_clamped("SEMANTIC_CACHE_MIN_QUALITY", 0.3, 0.0, 1.0);
        let cache_attachments = env_bool("SEMANTIC_CACHE_ATTACHMENTS", true);
        let (provider, dimensions, mut pipeline_error) = embedding_pipeline_info();
        let native_embeddings = if provider == PROVIDER_NAME {
            match NativeEmbeddings::from_env(dimensions as usize) {
                Ok(embedding) => Some(embedding),
                Err(error) => {
                    pipeline_error = error.to_string();
                    None
                }
            }
        } else {
            None
        };
        let version = cache_version_env();
        let cache_version = match &native_embeddings {
            Some(embedding) => format!("{version}:query-context-v2:{}", embedding.space()),
            None => format!("{version}:{provider}:{dimensions}"),
        };
        Self {
            enabled,
            threshold,
            ttl_seconds,
            max_items,
            max_prompt_chars,
            max_response_chars,
            min_quality,
            cache_attachments,
            provider,
            dimensions,
            pipeline_error,
            cache_version,
            native_embeddings,
        }
    }
}

pub fn router() -> Router {
    Router::new()
        .route("/api/semantic-cache", any(dispatch_action))
        .route("/api/semantic-cache/status", any(dispatch))
}

async fn dispatch_action(method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if method == Method::GET || method == Method::HEAD {
        return route_support::route_not_found();
    }
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method != Method::POST {
        return route_support::method_not_allowed();
    }
    let joined = tokio::task::spawn_blocking(move || handle_action(&headers, &body)).await;
    match joined {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => route_support::app_error_response(error),
        Err(_) => route_support::app_error_response(route_support::unhandled_error()),
    }
}

fn handle_action(headers: &HeaderMap, body: &[u8]) -> Result<Value, AppError> {
    let payload = route_support::read_json_object(headers, body, MAX_JSON_BODY_BYTES)?;
    let action = payload
        .get("action")
        .filter(|value| python_truthy(value))
        .map(value_str)
        .unwrap_or_else(|| "status".to_string())
        .trim()
        .to_ascii_lowercase();
    let root = crate::data_routes::workspace_root();
    match action.as_str() {
        "status" => Ok(json!({
            "ok": true,
            "semanticCache": semantic_cache_status_value(&root),
        })),
        "clear" => clear_semantic_cache(&root),
        _ => Err(AppError::invalid_payload(
            "Unsupported semantic cache action",
        )),
    }
}

fn clear_cache_db(db_path: &std::path::Path) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(db_path)
        .map_err(|err| format!("semantic cache clear failed: {err}"))?;
    let table_exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'semantic_cache_items'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if !table_exists {
        return Ok(());
    }
    conn.execute("DELETE FROM semantic_cache_items", [])
        .map(|_| ())
        .map_err(|err| format!("semantic cache clear failed: {err}"))
}

fn clear_semantic_cache(root: &std::path::Path) -> Result<Value, AppError> {
    if !crate::may_write_native_store("semantic_cache_store") {
        return Err(AppError {
            message: "The semantic cache is still written by the Python runtime, so this gateway refuses to clear it."
                .to_string(),
            code: WRITE_NOT_OWNED,
            status: 409,
        });
    }
    let db_path = root.join(".semantic-cache").join("cache.sqlite3");
    let clear_err = clear_cache_db(&db_path).err().unwrap_or_default();
    let mut status_value = semantic_cache_status_value(root);
    if !clear_err.is_empty() {
        if let Some(object) = status_value.as_object_mut() {
            object.insert("lastError".to_string(), Value::String(clear_err));
        }
        return Ok(json!({
            "ok": false,
            "semanticCache": status_value,
        }));
    }
    Ok(json!({
        "ok": true,
        "semanticCache": status_value,
    }))
}

async fn dispatch(method: Method) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return route_support::unallowed_api_method(method, Method::GET);
    }
    let joined = tokio::task::spawn_blocking(build_body).await;
    match joined {
        Ok(Ok(_)) if method == Method::HEAD => axum::http::StatusCode::OK.into_response(),
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => route_support::app_error_response(error),
        Err(_) if method == Method::HEAD => {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => route_support::app_error_response(route_support::unhandled_error()),
    }
}

fn cache_version_env() -> String {
    let raw = std::env::var("SEMANTIC_CACHE_VERSION").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "1".to_string()
    } else {
        trimmed.to_string()
    }
}

fn embedding_pipeline_info() -> (String, i64, String) {
    let requested = std::env::var("LOCAL_RAG_EMBEDDING_PROVIDER")
        .unwrap_or_else(|_| "hash".to_string())
        .trim()
        .to_ascii_lowercase();
    let dimensions = env_int_clamped(
        "LOCAL_RAG_EMBEDDING_DIMENSIONS",
        DEFAULT_EMBEDDING_DIMENSIONS,
        16,
        4_096,
    );
    if requested == PROVIDER_NAME {
        return (requested, dimensions, String::new());
    }
    if requested != "onnx" {
        return ("hash".to_string(), dimensions, String::new());
    }
    let model_path = std::env::var("LOCAL_RAG_ONNX_MODEL_PATH")
        .unwrap_or_default()
        .trim()
        .to_string();
    if model_path.is_empty() || !std::path::Path::new(&model_path).exists() {
        return (
            "hash".to_string(),
            dimensions,
            "LOCAL_RAG_ONNX_MODEL_PATH is not configured or does not exist".to_string(),
        );
    }
    let tokenizer_path = std::env::var("LOCAL_RAG_TOKENIZER_PATH")
        .unwrap_or_default()
        .trim()
        .to_string();
    if tokenizer_path.is_empty() || !std::path::Path::new(&tokenizer_path).exists() {
        return (
            "hash".to_string(),
            dimensions,
            "LOCAL_RAG_TOKENIZER_PATH is not configured or does not exist".to_string(),
        );
    }
    for (import_name, pip_name) in [
        ("numpy", "numpy"),
        ("onnxruntime", "onnxruntime"),
        ("tokenizers", "tokenizers"),
    ] {
        if !python_module_available(import_name) {
            return (
                "hash".to_string(),
                dimensions,
                format!("optional embedding dependency is missing: {pip_name}"),
            );
        }
    }
    ("onnx".to_string(), dimensions, String::new())
}

pub(crate) fn semantic_cache_status_value(root: &std::path::Path) -> Value {
    let settings = SemanticCacheSettings::from_env();
    let db_path: PathBuf = root.join(".semantic-cache").join("cache.sqlite3");

    let mut items: i64 = 0;
    let mut hits: i64 = 0;
    let mut cache_err = String::new();
    if settings.enabled && db_path.is_file() {
        match open_readonly_sqlite(&db_path) {
            Ok(Some(conn)) => {
                match conn.query_row(
                    "SELECT COUNT(*) AS c, COALESCE(SUM(hit_count), 0) AS h FROM semantic_cache_items",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                ) {
                    Ok((c, h)) => {
                        items = c;
                        hits = h;
                    }
                    Err(err) => {
                        // A freshly created DB without table yet mirrors sqlite error capture cleanly
                        let msg = err.to_string();
                        if !msg.contains("no such table") {
                            cache_err = format!("semantic cache status failed: {msg}");
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(_) => {
                cache_err = "semantic cache status failed: unable to open database".to_string();
            }
        }
    }

    let last_error = if !cache_err.is_empty() {
        cache_err
    } else {
        settings.pipeline_error
    };

    json!({
        "enabled": settings.enabled,
        "databasePath": python_path_str(&db_path),
        "similarityThreshold": settings.threshold,
        "ttlSeconds": settings.ttl_seconds,
        "maxItems": settings.max_items,
        "items": items,
        "hits": hits,
        "embeddingProvider": settings.provider,
        "embeddingDimensions": settings.dimensions,
        "cacheVersion": settings.cache_version,
        "minQualityScore": settings.min_quality,
        "cacheAttachments": settings.cache_attachments,
        "lastError": last_error,
    })
}

fn build_body() -> Result<Value, AppError> {
    let root = crate::data_routes::workspace_root();
    Ok(json!({
        "ok": true,
        "semanticCache": semantic_cache_status_value(&root),
    }))
}

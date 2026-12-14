//! OpenAI-compatible `POST /v1/embeddings` and standard `POST /v1/rerank`
//! endpoints backed by the gateway's native loopback `llama-server` embedding
//! and reranking runtimes.

use axum::{
    Json,
    body::Bytes,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::native_embeddings::{
    self, MAX_BATCH, MAX_RERANK_CANDIDATES, NativeEmbeddings, NativeReranker,
};
use crate::scheduler_routes::env_int_clamped;

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_EMBEDDING_INPUTS: usize = 128;

type ApiError = (StatusCode, Json<Value>);

fn api_error(status: StatusCode, code: &'static str, message: &str) -> ApiError {
    let kind = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "server_error"
    };
    (
        status,
        Json(json!({
            "error": {
                "type": kind,
                "code": code,
                "message": message,
            }
        })),
    )
}

fn parse_embedding_inputs(raw: &Value) -> Result<Vec<String>, &'static str> {
    if let Some(single) = raw.as_str() {
        if single.trim().is_empty() {
            return Err("input must not be empty");
        }
        return Ok(vec![single.to_string()]);
    }
    let items = raw
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or("input must be a non-empty string or array of strings")?;
    if items.len() > MAX_EMBEDDING_INPUTS {
        return Err("input exceeds the maximum batch limit of 128 items");
    }
    let mut texts = Vec::with_capacity(items.len());
    for item in items {
        let text = item
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("Every input item must be a non-empty string")?;
        texts.push(text.to_string());
    }
    Ok(texts)
}

fn encode_vector_base64(vector: &[f64]) -> String {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&(*value as f32).to_le_bytes());
    }
    STANDARD.encode(bytes)
}

pub(crate) async fn post_embeddings(body: Bytes) -> Result<Response, ApiError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Request body exceeds the 2 MiB limit",
        ));
    }
    let raw: Value = serde_json::from_slice(&body).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_payload",
            "Request must be valid JSON",
        )
    })?;
    let inputs = parse_embedding_inputs(&raw["input"])
        .map_err(|msg| api_error(StatusCode::BAD_REQUEST, "invalid_payload", msg))?;
    let encoding_format = match raw["encoding_format"].as_str() {
        None | Some("float") => "float",
        Some("base64") => "base64",
        Some(_) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_payload",
                "encoding_format must be float or base64",
            ));
        }
    };
    let requested_model = raw["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if !native_embeddings::selected() {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "LOCAL_EMBEDDINGS_UNAVAILABLE",
            "Configure LOCAL_RAG_EMBEDDING_PROVIDER=llama_server to serve /v1/embeddings",
        ));
    }
    let dimensions = env_int_clamped("LOCAL_RAG_EMBEDDING_DIMENSIONS", 128, 16, 4_096) as usize;
    let embeddings = NativeEmbeddings::from_env(dimensions).map_err(|msg| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "LOCAL_EMBEDDINGS_UNAVAILABLE",
            msg,
        )
    })?;
    if let Some(requested) = requested_model.as_deref() {
        if requested != embeddings.model() {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                "model_not_found",
                "The requested local embedding model is not configured",
            ));
        }
    }
    let model_name = embeddings.model().to_string();
    let prompt_tokens: usize = inputs
        .iter()
        .map(|text| text.chars().count().div_ceil(4).max(1))
        .sum();
    let vectors = tokio::task::spawn_blocking(move || {
        let mut all = Vec::with_capacity(inputs.len());
        for chunk in inputs.chunks(MAX_BATCH) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let batch = embeddings.embed(&refs)?;
            all.extend(batch);
        }
        Ok::<Vec<Vec<f64>>, &'static str>(all)
    })
    .await
    .map_err(|_| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "LOCAL_EMBEDDINGS_UNAVAILABLE",
            "Local embedding task failed",
        )
    })?
    .map_err(|msg| api_error(StatusCode::BAD_GATEWAY, "LOCAL_EMBEDDINGS_UNAVAILABLE", msg))?;

    let data: Vec<Value> = vectors
        .into_iter()
        .enumerate()
        .map(|(index, vector)| {
            let encoded = if encoding_format == "base64" {
                json!(encode_vector_base64(&vector))
            } else {
                json!(vector)
            };
            json!({
                "object": "embedding",
                "index": index,
                "embedding": encoded,
            })
        })
        .collect();

    Ok(Json(json!({
        "object": "list",
        "data": data,
        "model": model_name,
        "usage": {
            "prompt_tokens": prompt_tokens,
            "total_tokens": prompt_tokens,
        },
    }))
    .into_response())
}

pub(crate) async fn post_rerank(body: Bytes) -> Result<Response, ApiError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Request body exceeds the 2 MiB limit",
        ));
    }
    let raw: Value = serde_json::from_slice(&body).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_payload",
            "Request must be valid JSON",
        )
    })?;
    let query = raw["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_payload",
                "query must be a non-empty string",
            )
        })?
        .to_string();
    let docs_raw = raw["documents"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_payload",
                "documents must be a non-empty array",
            )
        })?;
    if docs_raw.len() > MAX_RERANK_CANDIDATES {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_payload",
            "documents exceeds the maximum limit of 32 candidates",
        ));
    }
    let mut documents = Vec::with_capacity(docs_raw.len());
    for item in docs_raw {
        let text = item
            .as_str()
            .or_else(|| item["text"].as_str())
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_payload",
                    "Each document must be a non-empty string or object with a text field",
                )
            })?;
        documents.push(text.to_string());
    }
    let top_n = match raw.get("top_n").filter(|v| !v.is_null()) {
        None => documents.len(),
        Some(value) => value
            .as_u64()
            .filter(|n| *n >= 1)
            .map(|n| (n as usize).min(documents.len()))
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_payload",
                    "top_n must be a positive integer",
                )
            })?,
    };
    let return_documents = raw["return_documents"] == true;
    let requested_model = raw["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let reranker = NativeReranker::from_env()
        .map_err(|msg| api_error(StatusCode::SERVICE_UNAVAILABLE, "LOCAL_RERANKER_UNAVAILABLE", msg))?
        .ok_or_else(|| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "LOCAL_RERANKER_UNAVAILABLE",
                "Configure LOCAL_RAG_RERANKER_BASE_URL and LOCAL_RAG_RERANKER_MODEL to serve /v1/rerank",
            )
        })?;
    if let Some(requested) = requested_model.as_deref() {
        if requested != reranker.model() {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                "model_not_found",
                "The requested local reranker model is not configured",
            ));
        }
    }
    let model_name = reranker.model().to_string();
    let docs_copy = documents.clone();
    let scores = tokio::task::spawn_blocking(move || reranker.rank(&query, &docs_copy))
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "LOCAL_RERANKER_UNAVAILABLE",
                "Local reranker task failed",
            )
        })?
        .map_err(|msg| api_error(StatusCode::BAD_GATEWAY, "LOCAL_RERANKER_UNAVAILABLE", msg))?;

    let results: Vec<Value> = scores
        .into_iter()
        .take(top_n)
        .map(|entry| {
            let mut item = json!({
                "index": entry.index,
                "relevance_score": entry.relevance_score,
            });
            if return_documents {
                item["document"] = json!({"text": documents[entry.index]});
            }
            item
        })
        .collect();

    Ok(Json(json!({
        "model": model_name,
        "results": results,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_batch_embedding_inputs_and_encodes_base64() {
        assert_eq!(
            parse_embedding_inputs(&json!("hello")).unwrap(),
            vec!["hello"]
        );
        assert_eq!(
            parse_embedding_inputs(&json!(["a", "b"])).unwrap(),
            vec!["a", "b"]
        );
        assert!(parse_embedding_inputs(&json!("")).is_err());
        assert!(parse_embedding_inputs(&json!([])).is_err());
        let encoded = encode_vector_base64(&[1.0, 0.0]);
        let decoded = STANDARD.decode(encoded).unwrap();
        assert_eq!(decoded.len(), 8);
        assert_eq!(f32::from_le_bytes(decoded[0..4].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(decoded[4..8].try_into().unwrap()), 0.0);
    }
}

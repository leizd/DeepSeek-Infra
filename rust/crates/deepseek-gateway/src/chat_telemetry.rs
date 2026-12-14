//! Per-turn metadata shared by the /v1 adapters and Workbench local inference.
use std::path::{Path, PathBuf};
use std::time::Instant;

use axum::{http::header, response::Response};
use serde_json::{Value, json};

use crate::trace_writer::{TraceRecordInput, record_reserved_trace, reserve_trace_id};

/// Only carry scope fields into the ledger. A provider cache key is not a billing scope.
pub(crate) fn scope_payload(request: &Value) -> Value {
    let project = crate::native_rag::chat_project(request);
    json!({
        "projectId": project,
        "activeProjectId": request["activeProjectId"].as_str(),
        "memoryScope": request["memoryScope"].as_str(),
    })
}

pub(crate) struct ChatTrace {
    id: Option<String>,
    root: PathBuf,
    model: String,
    streaming: bool,
    provider: &'static str,
    started: Instant,
}

impl ChatTrace {
    pub(crate) fn new(root: &Path, model: &str, streaming: bool, provider: &'static str) -> Self {
        Self {
            id: reserve_trace_id(),
            root: root.to_path_buf(),
            model: model.to_owned(),
            streaming,
            provider,
            started: Instant::now(),
        }
    }

    pub(crate) fn id(&self) -> Option<String> {
        self.id.clone()
    }

    /// Call from the same blocking task that settles usage and populates the cache.
    pub(crate) fn finish(self, output: &Value, hit: bool, error: &str) -> Option<String> {
        let id = self.id?;
        record_reserved_trace(
            &self.root,
            TraceRecordInput {
                kind: "chat",
                title: &format!("chat:{}", self.model),
                status: if error.is_empty() {
                    "completed"
                } else {
                    "error"
                },
                duration_ms: i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX),
                metadata: &json!({
                    "model": self.model, "stream": self.streaming, "semanticCacheHit": hit,
                }),
                span_name: "chat.completions",
                span_kind: if hit { "semantic_cache" } else { self.provider },
                input: &json!({"model": self.model}),
                output,
                error,
            },
            id,
        )
    }

    pub(crate) async fn record(self, output: Value, hit: bool, error: String) -> Option<String> {
        self.id.as_ref()?;
        tokio::task::spawn_blocking(move || self.finish(&output, hit, &error))
            .await
            .ok()
            .flatten()
    }
}

pub(crate) fn completion_headers(
    mut response: Response,
    trace: Option<String>,
    cache: Option<bool>,
    dropped: usize,
) -> Response {
    if let Some(trace) = trace.and_then(|id| header::HeaderValue::from_str(&id).ok()) {
        response.headers_mut().insert("x-deepseek-trace-id", trace);
    }
    if let Some(hit) = cache {
        response.headers_mut().insert(
            "x-deepseek-semantic-cache",
            header::HeaderValue::from_static(if hit { "hit" } else { "miss" }),
        );
    }
    if dropped > 0 {
        let value =
            header::HeaderValue::from_str(&dropped.to_string()).expect("message count header");
        response
            .headers_mut()
            .insert("x-deepseek-context-dropped-messages", value);
    }
    response
}

pub(crate) fn provider_headers(
    mut response: Response,
    provider_model: &str,
    failover_count: usize,
) -> Response {
    if let Ok(value) = header::HeaderValue::from_str(provider_model) {
        response
            .headers_mut()
            .insert("x-deepseek-provider-used", value);
    }
    if failover_count > 0 {
        if let Ok(value) = header::HeaderValue::from_str(&failover_count.to_string()) {
            response
                .headers_mut()
                .insert("x-deepseek-failover-count", value);
        }
    }
    response
}

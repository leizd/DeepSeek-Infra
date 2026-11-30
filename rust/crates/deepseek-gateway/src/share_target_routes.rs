//! Native PWA Share Target handlers: `POST /share-target` and `GET /api/share-target`.
//!
//! Mirrors `deepseek_infra/web/server.py`:
//! - `POST /share-target` enforces `public_host_allowed` (403 on disallowed `Host`),
//!   parses multipart form fields and uploaded files, extracts attachments into the file
//!   cache via `deepseek_policy::file_upload::extract_uploaded_file`, stores the short-lived
//!   share payload in memory for 30 minutes, and responds with `303 See Other` to `/?share=<id>`.
//! - `GET /api/share-target?id=<id>` (protected by `require_production_auth`) pops the stored
//!   payload or returns `404 {"error": "Shared content expired", "code": "not_found"}`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::Query;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::any};
use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::file_upload::{MAX_SHARE_FIELD_CHARS, extract_uploaded_file};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth;
use crate::file_text_route::{declared_content_length, parse_multipart_form};
use crate::route_support;
use crate::scheduler_routes::env_bool;

const SHARE_TARGET_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_STORED_SHARES: usize = 256;

#[derive(Debug, Deserialize, Default)]
pub struct ShareTargetQuery {
    pub id: Option<String>,
}

struct ShareEntry {
    created_at: Instant,
    payload: Value,
}

fn store() -> &'static Mutex<BTreeMap<String, ShareEntry>> {
    static SHARES: OnceLock<Mutex<BTreeMap<String, ShareEntry>>> = OnceLock::new();
    SHARES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn router() -> Router {
    Router::new()
        .route("/api/share-target", any(api_share_target))
        .route("/share-target", any(share_target_post))
}

async fn api_share_target(method: Method, Query(query): Query<ShareTargetQuery>) -> Response {
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return route_support::unallowed_api_method(method, Method::POST);
    }
    let Some(payload) = pop_share_target_payload(query.id.as_deref().unwrap_or("")) else {
        return route_support::app_error_response(AppError::not_found("Shared content expired"));
    };
    if method == Method::HEAD {
        return StatusCode::OK.into_response();
    }
    Json(json!({
        "ok": true,
        "share": payload,
    }))
    .into_response()
}

async fn share_target_post(method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method != Method::POST {
        return route_support::method_not_allowed();
    }
    if !auth::public_host_allowed(&headers) {
        return route_support::app_error_response(AppError {
            message: "Host not allowed".to_string(),
            code: codes::FORBIDDEN,
            status: 403,
        });
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_length = match declared_content_length(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        body.len(),
    ) {
        Ok(length) => length,
        Err(error) => return route_support::app_error_response(error),
    };
    let root = crate::data_routes::workspace_root();
    let ocr_enabled = env_bool("OCR_ENABLED", false);
    let control = deepseek_policy::extraction_control::FileProcessingControl::default();
    let _cancel_on_drop = control.cancel_on_drop();
    let joined = tokio::task::spawn_blocking(move || {
        control.run(|| process_share_post(&root, &content_type, content_length, &body, ocr_enabled))
    })
    .await;
    match joined {
        Ok(Ok(share_id)) => redirect_to_share(&share_id),
        Ok(Err(error)) => route_support::app_error_response(error),
        Err(_) => route_support::app_error_response(route_support::unhandled_error()),
    }
}

fn redirect_to_share(share_id: &str) -> Response {
    let location = format!("/?share={share_id}");
    let Ok(header_value) = HeaderValue::from_str(&location) else {
        return route_support::app_error_response(route_support::unhandled_error());
    };
    let mut response = StatusCode::SEE_OTHER.into_response();
    response
        .headers_mut()
        .insert(header::LOCATION, header_value);
    response
}

fn process_share_post(
    root: &Path,
    content_type: &str,
    content_length: usize,
    body: &[u8],
    ocr_enabled: bool,
) -> Result<String, AppError> {
    let form = parse_multipart_form(content_type, content_length, body)?;
    let title = first_form_value(&form.fields, "title");
    let text = first_form_value(&form.fields, "text");
    let url = first_form_value(&form.fields, "url");
    let mut prompt = share_target_prompt(&title, &text, &url);

    let mut attachments = Vec::new();
    let mut errors = Vec::new();
    for file in &form.files {
        deepseek_policy::extraction_control::check()?;
        match extract_uploaded_file(
            root,
            &file.filename,
            &file.content_type,
            &file.data,
            ocr_enabled,
            None,
        ) {
            Ok(extracted) => attachments.push(extracted),
            Err(error) => errors.push(json!({
                "name": file.filename,
                "error": error.message,
                "code": error.code,
                "status": error.status,
            })),
        }
    }
    if prompt.is_empty() && attachments.is_empty() && !errors.is_empty() {
        prompt = "Please process this shared file. Some files could not be extracted; the import errors are attached.".to_string();
    }
    store_share_target_payload(json!({
        "prompt": prompt,
        "attachments": attachments,
        "errors": errors,
    }))
}

fn first_form_value(fields: &BTreeMap<String, Vec<String>>, name: &str) -> String {
    fields
        .get(name)
        .and_then(|values| values.first())
        .map(|value| value.trim().chars().take(MAX_SHARE_FIELD_CHARS).collect())
        .unwrap_or_default()
}

pub(crate) fn share_target_prompt(title: &str, text: &str, url: &str) -> String {
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("Title: {title}"));
    }
    if !url.is_empty() {
        parts.push(format!("URL: {url}"));
    }
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(
        "Please help me process this shared content:\n\n{}",
        parts.join("\n\n")
    )
}

fn cleanup_expired(entries: &mut BTreeMap<String, ShareEntry>, now: Instant) {
    entries.retain(|_, entry| now.duration_since(entry.created_at) < SHARE_TARGET_TTL);
    while entries.len() >= MAX_STORED_SHARES {
        let Some(oldest_key) = entries
            .iter()
            .min_by_key(|(_, entry)| entry.created_at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        entries.remove(&oldest_key);
    }
}

pub(crate) fn store_share_target_payload(payload: Value) -> Result<String, AppError> {
    let share_id = SystemEntropy.new_file_id()?;
    let now = Instant::now();
    let mut guard = store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cleanup_expired(&mut guard, now);
    guard.insert(
        share_id.clone(),
        ShareEntry {
            created_at: now,
            payload,
        },
    );
    Ok(share_id)
}

pub(crate) fn pop_share_target_payload(share_id: &str) -> Option<Value> {
    let key = share_id.trim();
    if key.is_empty() {
        return None;
    }
    let now = Instant::now();
    let mut guard = store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let removed = guard.remove(key);
    cleanup_expired(&mut guard, now);
    removed
        .filter(|entry| now.duration_since(entry.created_at) < SHARE_TARGET_TTL)
        .map(|entry| entry.payload)
}

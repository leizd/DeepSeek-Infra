//! Explicit Go-proxied backup target lifecycle routes:
//! - `GET /api/workspace/backup-targets`
//! - `POST /api/workspace/backup-targets`
//! - `POST /api/workspace/backup-targets/register-new`
//! - `DELETE /api/workspace/backup-targets/{target_id}`
//! - `POST /api/workspace/backup-targets/{target_id}/adopt`
//! - `POST /api/workspace/backup-targets/{target_id}/activate`
//! - `POST /api/workspace/backup-targets/{target_id}/probe`
//!
//! Go owns the `target` domain in its SQLite control store and dispatches these
//! endpoints via `/api/workspace/backup-targets` and `/api/workspace/backup-targets/`
//! in `go/internal/api/public.go` (`backup_targets.go` / `backup_target_writes.go`).

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{OriginalUri, Path};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::Value;

pub fn router() -> Router {
    Router::new()
        .route("/api/workspace/backup-targets", any(dispatch_target))
        .route(
            "/api/workspace/backup-targets/register-new",
            any(dispatch_target),
        )
        .route(
            "/api/workspace/backup-targets/:target_id",
            any(dispatch_target),
        )
        .route(
            "/api/workspace/backup-targets/:target_id/adopt",
            any(dispatch_target),
        )
        .route(
            "/api/workspace/backup-targets/:target_id/activate",
            any(dispatch_target),
        )
        .route(
            "/api/workspace/backup-targets/:target_id/probe",
            any(dispatch_target_probe),
        )
}

async fn dispatch_target(
    method: Method,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
    crate::control_proxy::proxy_api_to_go(method, headers, uri, body).await
}

async fn dispatch_target_probe(
    Path(target_id): Path<String>,
    method: Method,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
    let response = crate::control_proxy::proxy_api_to_go(method.clone(), headers, uri, body).await;
    if method != Method::POST
        || response.status() != StatusCode::OK
        || !crate::may_write_native_store("backup_dr_ledger_store")
    {
        return response;
    }
    let (parts, resp_body) = response.into_parts();
    let Ok(bytes) = to_bytes(resp_body, 4 * 1024 * 1024).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if let Ok(doc) = serde_json::from_slice::<Value>(&bytes) {
        if doc.get("kind").and_then(Value::as_str) == Some("s3") {
            let scheduled_ready = doc
                .get("scheduledBackupReady")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let probe = doc.get("probe");
            let observed_at = probe
                .and_then(|p| p.get("probedAt"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    crate::backup_catalog_routes::utc_iso_from_unix(
                        crate::backup_dr_slo_routes::now_unix_secs(),
                    )
                });
            let integrity_mode = probe
                .and_then(|p| p.get("capabilities"))
                .and_then(|c| c.get("integrityMode"))
                .and_then(Value::as_str);
            let status = if scheduled_ready { "ok" } else { "error" };
            let reason = if scheduled_ready {
                None
            } else {
                doc.get("detail")
                    .and_then(Value::as_str)
                    .or_else(|| doc.get("status").and_then(Value::as_str))
            };
            let _ = crate::backup_dr_audit_routes::record_target_evidence(
                &target_id,
                &observed_at,
                scheduled_ready,
                integrity_mode,
                status,
                reason.map(|s| &s[..s.len().min(100)]),
                probe,
            );
        }
    }
    Response::from_parts(parts, Body::from(bytes)).into_response()
}

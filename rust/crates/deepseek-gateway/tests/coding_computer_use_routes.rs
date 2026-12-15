//! Integration tests verifying that `/api/coding/*` and `/api/computer-use/*`
//! are mounted directly on `deepseek_gateway::create_app()` ahead of the Go catch-all proxy.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn create_app_mounts_computer_use_and_coding_status_routes() {
    let app = deepseek_gateway::create_app();

    let cu_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/computer-use/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cu_resp.status(), StatusCode::OK);
    let cu_bytes = axum::body::to_bytes(cu_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let cu_body: Value = serde_json::from_slice(&cu_bytes).unwrap();
    assert!(cu_body.get("browserControlEnabled").is_some());
    assert!(cu_body.get("sandboxMode").is_some());

    let probe_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/coding/sandbox/probe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(probe_resp.status(), StatusCode::OK);
    let probe_bytes = axum::body::to_bytes(probe_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let probe_body: Value = serde_json::from_slice(&probe_bytes).unwrap();
    assert_eq!(probe_body["ok"], true);
    assert!(probe_body.get("hostOs").is_some());

    let missing_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/coding/sessions/nonexistent_run_999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
}

//! Integration tests verifying that Rust gateway backup/DR/resilience read
//! paths consult Go's authoritative control-plane endpoints when configured
//! (`GO_CONTROL_ADDR` / `DEEPSEEK_GO_CONTROL_URL`) and fall back cleanly to
//! local projections only when Go is unconfigured or unpromoted (`503`).

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, Request, StatusCode, header},
    routing::any,
};
use deepseek_gateway::create_production_app;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "go-control-reader-token";
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, String)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(name, value)| {
                let previous = std::env::var(name).ok();
                unsafe { std::env::set_var(name, value) };
                (*name, previous)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

#[derive(Clone)]
struct MockGoState {
    expected_token: String,
    authoritative: bool,
    targets: Vec<Value>,
    policies: Vec<Value>,
    seen_paths: Arc<Mutex<Vec<String>>>,
}

async fn start_mock_go(state: MockGoState) -> String {
    let router = Router::new()
        .route(
            "/api/*rest",
            any(
                |State(st): State<MockGoState>,
                 headers: HeaderMap,
                 OriginalUri(uri): OriginalUri| async move {
                    let host = headers
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if host != "127.0.0.1" {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error": {"code": "FORBIDDEN_HOST"}})),
                        );
                    }
                    let expected_auth = format!("Bearer {}", st.expected_token);
                    let got_auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if got_auth != expected_auth {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": {"code": "UNAUTHORIZED"}})),
                        );
                    }
                    st.seen_paths.lock().unwrap().push(uri.path().to_string());
                    if !st.authoritative {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": {"code": "GO_CONTROL_NOT_AUTHORITATIVE"}})),
                        );
                    }
                    match uri.path() {
                        "/api/workspace/backup-targets" => (
                            StatusCode::OK,
                            Json(json!({
                                "targets": st.targets,
                                "health": [],
                            })),
                        ),
                        "/api/workspace/backup-policies" => (
                            StatusCode::OK,
                            Json(json!({
                                "policies": st.policies,
                                "nextRuns": {},
                            })),
                        ),
                        _ => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"code": "NOT_FOUND"}})),
                        ),
                    }
                },
            ),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn init_static_ui(static_root: &Path) {
    fs::create_dir_all(static_root.join("ui")).unwrap();
    fs::write(static_root.join("ui/index.html"), "<main>ui</main>").unwrap();
}

fn init_filesystem_target(target_dir: &Path, target_id: &str, nonce: &str) {
    fs::create_dir_all(target_dir).unwrap();
    fs::write(
        target_dir.join(".deepseek-infra-backup-target.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 3,
            "targetId": target_id,
            "targetNonce": nonce,
            "targetGeneration": 1,
        }))
        .unwrap(),
    )
    .unwrap();
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1");
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let bytes = match body {
        Some(val) => {
            let encoded = serde_json::to_vec(&val).unwrap();
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, encoded.len().to_string());
            encoded
        }
        None => Vec::new(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), 65_536).await.unwrap();
    let parsed = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, parsed)
}

#[tokio::test]
async fn go_authoritative_targets_and_policies_drive_native_catalog_retention_and_forecast() {
    let _lock = ENV_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    init_static_ui(static_root.path());

    // Leave AUTH_TOKEN empty so outgoing Go lookups must read `.auth-token`.
    let file_token = "file-fallback-secret";
    fs::write(root.path().join(".auth-token"), format!("{file_token}\n")).unwrap();

    let go_target_dir = root.path().join("go-target-dir");
    init_filesystem_target(&go_target_dir, "go-fs-target", "nonce-go-fs-1");

    let seen_paths = Arc::new(Mutex::new(Vec::new()));
    let go_url = start_mock_go(MockGoState {
        expected_token: file_token.to_string(),
        authoritative: true,
        targets: vec![json!({
            "targetId": "go-fs-target",
            "label": "Go Authoritative Target",
            "kind": "filesystem",
            "path": go_target_dir.to_string_lossy(),
            "targetNonce": "nonce-go-fs-1",
            "status": "active",
        })],
        policies: vec![json!({
            "policyId": "go-pol-1",
            "name": "Go Policy",
            "targetId": "go-fs-target",
            "enabled": true,
            "schedule": "0 * * * *",
            "timezone": "UTC",
        })],
        seen_paths: Arc::clone(&seen_paths),
    })
    .await;

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", String::new()),
        ("AUTH_DISABLED", "true".to_string()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", "127.0.0.1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", String::new()),
        ("GO_CONTROL_ADDR", go_url),
        ("DEEPSEEK_GO_CONTROL_URL", String::new()),
    ]);
    let app = create_production_app(static_root.path()).unwrap();

    let (status, catalog) = send_json(
        &app,
        Method::GET,
        "/api/workspace/backup-catalog?targetId=go-fs-target",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "catalog body: {catalog}");
    assert_eq!(catalog["targetKind"], "filesystem");
    assert_eq!(catalog["chainValid"], true);
    assert_eq!(catalog["backups"], json!([]));

    let (status, preview) = send_json(
        &app,
        Method::POST,
        "/api/workspace/retention/preview",
        None,
        Some(json!({"policyId": "go-pol-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "preview body: {preview}");
    assert_eq!(
        preview["targetId"],
        Value::String(go_target_dir.to_string_lossy().into_owned())
    );
    assert_eq!(preview["keep"], json!([]));
    assert_eq!(preview["trash"], json!([]));

    let (status, forecast) = send_json(
        &app,
        Method::GET,
        "/api/workspace/resilience/forecast",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "forecast body: {forecast}");
    let target_ids: Vec<&str> = forecast["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["targetId"].as_str())
        .collect();
    assert!(
        target_ids.contains(&"go-fs-target"),
        "expected go-fs-target in forecast targets: {forecast}"
    );

    let (status, sim) = send_json(
        &app,
        Method::POST,
        "/api/workspace/resilience/simulate",
        None,
        Some(json!({"scenario": "AZ_FAILURE", "policyId": "go-pol-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "simulate body: {sim}");

    assert!(!root.path().join(".backup-control").exists());
    assert!(!root.path().join(".backup-policies").exists());
    assert!(!root.path().join(".backup-targets").exists());

    let seen = seen_paths.lock().unwrap().clone();
    assert!(seen.iter().any(|p| p == "/api/workspace/backup-targets"));
    assert!(seen.iter().any(|p| p == "/api/workspace/backup-policies"));
}

#[tokio::test]
async fn go_authoritative_deleted_target_or_policy_is_not_resurrected_from_stale_files() {
    let _lock = ENV_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    init_static_ui(static_root.path());

    let stale_dir = root.path().join("stale-fs-dir");
    init_filesystem_target(&stale_dir, "stale-fs", "nonce-stale-1");
    fs::create_dir_all(root.path().join(".backup-targets")).unwrap();
    fs::write(
        root.path().join(".backup-targets/stale-fs.json"),
        serde_json::to_vec(&json!({
            "targetId": "stale-fs",
            "label": "Stale Local Target",
            "kind": "filesystem",
            "path": stale_dir.to_string_lossy(),
            "targetNonce": "nonce-stale-1",
            "status": "active",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(root.path().join(".backup-policies")).unwrap();
    fs::write(
        root.path().join(".backup-policies/stale-pol.json"),
        serde_json::to_vec(&json!({
            "policyId": "stale-pol",
            "name": "Stale Local Policy",
            "targetId": "stale-fs",
            "enabled": true,
            "schedule": "0 * * * *",
            "timezone": "UTC",
        }))
        .unwrap(),
    )
    .unwrap();

    let go_url = start_mock_go(MockGoState {
        expected_token: TEST_TOKEN.to_string(),
        authoritative: true,
        targets: Vec::new(),
        policies: Vec::new(),
        seen_paths: Arc::new(Mutex::new(Vec::new())),
    })
    .await;

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", "false".to_string()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", "127.0.0.1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", String::new()),
        ("GO_CONTROL_ADDR", go_url),
        ("DEEPSEEK_GO_CONTROL_URL", String::new()),
    ]);
    let app = create_production_app(static_root.path()).unwrap();

    let (status, _) = send_json(
        &app,
        Method::GET,
        "/api/workspace/backup-catalog?targetId=stale-fs",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/workspace/retention/preview",
        Some(TEST_TOKEN),
        Some(json!({"policyId": "stale-pol"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, forecast) = send_json(
        &app,
        Method::GET,
        "/api/workspace/resilience/forecast",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "forecast body: {forecast}");
    let target_ids: Vec<&str> = forecast["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["targetId"].as_str())
        .collect();
    assert!(!target_ids.contains(&"stale-fs"));
}

#[tokio::test]
async fn go_503_unpromoted_falls_back_cleanly_to_local_control_projections() {
    let _lock = ENV_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    init_static_ui(static_root.path());

    let local_dir = root.path().join("local-fs-dir");
    init_filesystem_target(&local_dir, "local-fs", "nonce-local-1");
    fs::create_dir_all(root.path().join(".backup-targets")).unwrap();
    fs::write(
        root.path().join(".backup-targets/local-fs.json"),
        serde_json::to_vec(&json!({
            "targetId": "local-fs",
            "label": "Local Target",
            "kind": "filesystem",
            "path": local_dir.to_string_lossy(),
            "targetNonce": "nonce-local-1",
            "status": "active",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(root.path().join(".backup-policies")).unwrap();
    fs::write(
        root.path().join(".backup-policies/local-pol.json"),
        serde_json::to_vec(&json!({
            "policyId": "local-pol",
            "name": "Local Policy",
            "targetId": "local-fs",
            "enabled": true,
            "schedule": "0 * * * *",
            "timezone": "UTC",
        }))
        .unwrap(),
    )
    .unwrap();

    let go_url = start_mock_go(MockGoState {
        expected_token: TEST_TOKEN.to_string(),
        authoritative: false,
        targets: Vec::new(),
        policies: Vec::new(),
        seen_paths: Arc::new(Mutex::new(Vec::new())),
    })
    .await;

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", "false".to_string()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", "127.0.0.1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", String::new()),
        ("GO_CONTROL_ADDR", go_url),
        ("DEEPSEEK_GO_CONTROL_URL", String::new()),
    ]);
    let app = create_production_app(static_root.path()).unwrap();

    let (status, catalog) = send_json(
        &app,
        Method::GET,
        "/api/workspace/backup-catalog?targetId=local-fs",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "catalog body: {catalog}");
    assert_eq!(catalog["targetKind"], "filesystem");
    assert_eq!(catalog["chainValid"], true);

    let (status, preview) = send_json(
        &app,
        Method::POST,
        "/api/workspace/retention/preview",
        Some(TEST_TOKEN),
        Some(json!({"policyId": "local-pol"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "preview body: {preview}");
    assert_eq!(
        preview["targetId"],
        Value::String(local_dir.to_string_lossy().into_owned())
    );

    let (status, forecast) = send_json(
        &app,
        Method::GET,
        "/api/workspace/resilience/forecast",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "forecast body: {forecast}");
    let target_ids: Vec<&str> = forecast["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["targetId"].as_str())
        .collect();
    assert!(target_ids.contains(&"local-fs"));
}

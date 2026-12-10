//! `GET /api/workspace/resilience/federation` through the production router.
//!
//! The body is pinned against the frozen 5.0.0 `federation-readiness-snapshot-v1`
//! contract with the route's fixed wire list. The call does not create a store.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const TEST_TOKEN: &str = "resilience-federation-route-token";

static ENV_BUSY: AtomicBool = AtomicBool::new(false);

struct EnvLock;
impl EnvLock {
    fn acquire() -> Self {
        while ENV_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
        Self
    }
}
impl Drop for EnvLock {
    fn drop(&mut self) {
        ENV_BUSY.store(false, Ordering::Release);
    }
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}
impl EnvGuard {
    fn set(pairs: &[(&'static str, String)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(name, value)| {
                let previous = std::env::var(name).ok();
                unsafe { std::env::set_var(name, value) }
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

struct Fixture {
    root: tempfile::TempDir,
    _static_root: tempfile::TempDir,
    _env: EnvGuard,
    app: axum::Router,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("workspace");
        let static_root = tempfile::tempdir().expect("static");
        std::fs::create_dir_all(static_root.path().join("ui")).unwrap();
        std::fs::write(static_root.path().join("ui/index.html"), "<main>ui</main>").unwrap();
        let env = EnvGuard::set(&[
            (
                "DEEPSEEK_INFRA_ROOT",
                root.path().to_str().expect("utf-8").to_string(),
            ),
            ("AUTH_TOKEN", TEST_TOKEN.to_string()),
            ("DEEPSEEK_RUNTIME_MODE", String::new()),
            ("GO_CONTROL_ADDR", String::new()),
            ("DEEPSEEK_GO_CONTROL_URL", String::new()),
        ]);
        let app = create_production_app(static_root.path()).expect("app");
        Self {
            root,
            _static_root: static_root,
            _env: env,
            app,
        }
    }

    async fn request(&self, method: &str, uri: &str, auth: bool) -> (StatusCode, Value, Vec<u8>) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1");
        if auth {
            request = request.header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, body, bytes.to_vec())
    }
}

fn verify_snapshot_digest(body: &Value) -> bool {
    let Some(object) = body.as_object() else {
        return false;
    };
    let Some(recorded) = object.get("snapshotDigest").and_then(Value::as_str) else {
        return false;
    };
    let unsigned: BTreeMap<_, _> = object
        .iter()
        .filter(|(key, _)| *key != "snapshotDigest")
        .collect();
    let encoded = serde_json::to_vec(&unsigned).expect("snapshot JSON");
    format!("{:x}", Sha256::digest(&encoded)) == recorded
}

fn stable(value: &Value) -> Value {
    let mut copy = value.clone();
    if let Some(object) = copy.as_object_mut() {
        object.remove("generatedAt");
        object.remove("snapshotDigest");
    }
    copy
}

fn assert_timestamp(body: &Value) {
    let generated = body["generatedAt"].as_str().unwrap_or("");
    assert!(
        generated.len() == 20
            && generated.ends_with('Z')
            && generated.as_bytes().get(10) == Some(&b'T'),
        "generatedAt={generated}"
    );
    let digest = body["snapshotDigest"].as_str().unwrap_or("");
    assert!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "digest={digest}"
    );
}

#[tokio::test]
async fn federation_snapshot_matches_the_pure_builder_without_creating_a_store() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.root.path();

    let (status, body, _) = fixture
        .request("GET", "/api/workspace/resilience/federation", false)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body,
        json!({"error": "Auth required", "code": "unauthorized"})
    );

    let cases = [
        ("/api/workspace/resilience/federation", "local"),
        ("/api/workspace/resilience/federation?fleetId=", "local"),
        ("/api/workspace/resilience/federation?other=1", "local"),
        (
            "/api/workspace/resilience/federation?fleetid=other",
            "local",
        ),
        (
            "/api/workspace/resilience/federation?fleetId=east-1",
            "east-1",
        ),
        (
            "/api/workspace/resilience/federation?fleetId=first&fleetId=second",
            "first",
        ),
        ("/api/workspace/resilience/federation?fleetId=0", "0"),
        (
            "/api/workspace/resilience/federation?fleetId=Local%20",
            "Local ",
        ),
        (
            "/api/workspace/resilience/federation?fleetId=%E4%B8%9C%E5%8C%BA",
            "东区",
        ),
        (
            "/api/workspace/resilience/federation?fleetId=%20%20%20",
            "   ",
        ),
    ];
    let frozen: Value =
        serde_json::from_str(include_str!("fixtures/federation_snapshot_python_v5.json"))
            .expect("archived federation fixture");
    let expected_cases = frozen["cases"].as_object().expect("fixture cases");
    assert_eq!(expected_cases.len(), 7);
    let mut http_bodies = Vec::new();
    for (uri, fleet_id) in cases {
        let (status, body, _) = fixture.request("GET", uri, true).await;
        let expected = expected_cases
            .get(fleet_id)
            .expect("archived federation case");
        let expected_body = &expected["body"];
        let expected_status =
            StatusCode::from_u16(expected["status"].as_u64().unwrap() as u16).unwrap();
        assert_eq!(
            status, expected_status,
            "uri={uri} body={body} expected={expected_body}"
        );
        if status == StatusCode::OK {
            assert_eq!(stable(&body), stable(expected_body), "uri={uri}");
            assert_timestamp(&body);
            assert!(
                verify_snapshot_digest(expected_body),
                "archived fixture digest"
            );
            http_bodies.push(body);
        } else {
            assert_eq!(&body, expected_body, "uri={uri}");
        }
    }

    for body in &http_bodies {
        assert!(
            verify_snapshot_digest(body),
            "snapshotDigest mismatch: {body}"
        );
    }

    let (status, _, raw) = fixture
        .request("HEAD", "/api/workspace/resilience/federation", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(raw.is_empty());
    let (status, head_body, raw) = fixture
        .request(
            "HEAD",
            "/api/workspace/resilience/federation?fleetId=%20",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(raw.is_empty(), "HEAD error body={head_body}");

    let (status, body, _) = fixture
        .request("POST", "/api/workspace/resilience/federation", true)
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body, json!({"detail": "Method Not Allowed"}));

    // `journal` is served natively (it was Go-proxied before): an empty workspace
    // answers the oracle's empty list and still creates no store.
    let (status, body, _) = fixture
        .request("GET", "/api/workspace/resilience/journal", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));
    assert!(!root.join(".resilience-journal").exists());
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
}

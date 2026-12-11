//! `GET /api/workspace/backup-target-capabilities` through the production router.
//!
//! Pinned against the frozen 5.0.0 contract (previously validated against the
//! Python oracle with an S3 SDK stub). Also verifies the read-only invariant
//! that probing capabilities creates no workspace files.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use serde_json::Value;
use tower::ServiceExt;

const TEST_TOKEN: &str = "backup-target-capabilities-token";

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
            ("AUTH_DISABLED", String::new()),
            ("AUTH_ALLOWED_HOSTS", String::new()),
            ("HOST", String::new()),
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

    async fn request(
        &self,
        method: &str,
        token: bool,
    ) -> (StatusCode, Vec<u8>, Option<String>, Option<String>) {
        let mut request = Request::builder()
            .method(method)
            .uri("/api/workspace/backup-target-capabilities")
            .header(header::HOST, "127.0.0.1");
        if token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let header_value = |name: axum::http::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let allow = header_value(header::ALLOW);
        let access_control_methods = header_value(header::ACCESS_CONTROL_ALLOW_METHODS);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec(), allow, access_control_methods)
    }
}

fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found.sort();
    found
}

fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        found.push(relative);
        if path.is_dir() {
            walk(root, &path, found);
        }
    }
}

struct Case {
    name: &'static str,
    method: &'static str,
    token: bool,
    expected_status: u16,
    expected_body: &'static str,
    expected_allow: &'static str,
    expected_acam: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "get",
        method: "GET",
        token: true,
        expected_status: 200,
        expected_body: r#"{"s3TargetAvailable":true,"webdavTargetAvailable":false,"supportedKinds":["filesystem","s3"],"reservedKinds":["webdav"]}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "put-method-not-allowed",
        method: "PUT",
        token: true,
        expected_status: 405,
        expected_body: r#"{"detail":"Method Not Allowed"}"#,
        expected_allow: "OPTIONS",
        expected_acam: "",
    },
    Case {
        name: "options-global",
        method: "OPTIONS",
        token: true,
        expected_status: 204,
        expected_body: "",
        expected_allow: "",
        expected_acam: "GET, POST, PATCH, DELETE, OPTIONS",
    },
    Case {
        name: "no-token",
        method: "GET",
        token: false,
        expected_status: 401,
        expected_body: r#"{"error":"Auth required","code":"unauthorized"}"#,
        expected_allow: "",
        expected_acam: "",
    },
];

fn parse_body(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes).unwrap_or(Value::Null)
    }
}

#[tokio::test]
async fn backup_target_capabilities_match_the_s3_enabled_oracle() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.root.path().to_path_buf();
    let baseline = tree(&root);

    for case in CASES {
        let (status, body, allow, acam) = fixture.request(case.method, case.token).await;
        assert_eq!(status.as_u16(), case.expected_status, "{}", case.name);
        let want_body: Value = serde_json::from_str(case.expected_body).unwrap_or(Value::Null);
        assert_eq!(parse_body(&body), want_body, "{}", case.name);
        assert_eq!(
            allow.as_deref().unwrap_or(""),
            case.expected_allow,
            "{}: allow",
            case.name
        );
        if case.method == "OPTIONS" {
            assert_eq!(
                acam.as_deref().unwrap_or(""),
                case.expected_acam,
                "{}: access-control-allow-methods",
                case.name
            );
        }
    }

    // HEAD is answered by the native route without a body.
    let (status, body, _, _) = fixture.request("HEAD", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());

    assert_eq!(
        tree(&root),
        baseline,
        "the capability probe created or removed files"
    );
}

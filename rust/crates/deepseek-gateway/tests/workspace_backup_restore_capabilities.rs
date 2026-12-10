//! `GET /api/workspace/backups/capabilities` through the production router.
//!
//! Pinned against the frozen 5.0.0 contract in both stateless-MCP contributor
//! probe states (unavailable when `STATELESS_MCP_BACKUP_URL` is unset, and
//! available against a real local HTTP endpoint).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "backup-restore-capabilities-token";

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
            .uri("/api/workspace/backups/capabilities")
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

/// A minimal stateless-MCP capabilities endpoint for the external contributor
/// probe; answers every request with the contributor descriptor.
struct StatelessMcpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl StatelessMcpServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let body = br#"{"contributorId":"stateless-mcp","schemaVersion":1}"#;
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buffer = [0_u8; 4096];
                        let _ = stream.read(&mut buffer);
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}
impl Drop for StatelessMcpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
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

const EXPECTED_CAPABILITIES_UNAVAILABLE: &str = concat!(
    r#"{"ok":true,"schemaVersion":"deepseek-workspace-backup.v1","purpose":"restorable-backup","#,
    r#""encrypted":true,"encryptedBackupAvailable":true,"formats":["age-v1"],"#,
    r#""protectionModes":["none","passphrase","age-recipient"],"integrityVerified":true,"#,
    r#""modes":["full","project"],"restoreModes":["merge","project-copy","replace-empty"],"#,
    r#""coveragePolicies":["strict","best-effort"],"#,
    r#""includedByDefault":["projects","project-files","artifacts","memory","media","custom-skills-and-packs","automations","reminders"],"#,
    r#""optionalHistory":["agent-checkpoints","a2a-tasks","traces-and-run-history"],"#,
    r#""restoreProjection":{"projects":{"granularity":"project"},"project-files":{"granularity":"contributor"},"artifacts":{"granularity":"contributor"},"memory":{"granularity":"contributor"},"media":{"granularity":"contributor"},"custom-skills-and-packs":{"granularity":"contributor"},"automations":{"granularity":"contributor"},"reminders":{"granularity":"contributor"},"agent-checkpoints":{"granularity":"contributor"},"a2a-tasks":{"granularity":"contributor"},"traces-and-run-history":{"granularity":"contributor"},"frontend":{"granularity":"contributor"},"stateless-mcp":{"granularity":"contributor"}},"#,
    r#""externalContributors":[{"id":"stateless-mcp","available":false,"schemaVersion":1,"reason":"service unavailable"}],"#,
    r#""alwaysExcluded":[".auth-token",".env","active tasks","api-key","api_key","auth-token","bearer-token","credentials","credentials.json","rebuildable indexes","runtime locks","tavily-key"],"#,
    r#""limits":{"maxPackageBytes":2000000000,"maxExpandedBytes":5000000000,"maxEntries":10000,"maxPathLength":240}}"#
);

const CASES: &[Case] = &[
    Case {
        name: "get",
        method: "GET",
        token: true,
        expected_status: 200,
        expected_body: EXPECTED_CAPABILITIES_UNAVAILABLE,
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
async fn backup_restore_capabilities_match_the_oracle_in_both_probe_states() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.root.path().to_path_buf();

    // Probe state 1: no stateless-MCP endpoint configured; answers the
    // "service unavailable" contributor shape.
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
    assert_eq!(
        tree(&root),
        baseline,
        "the capability probe created or removed files"
    );

    // Probe state 2: a real external contributor endpoint is configured;
    // the contributor must report available.
    let server = StatelessMcpServer::start();
    let url = server.url();
    let _env = EnvGuard::set(&[("STATELESS_MCP_BACKUP_URL", url)]);
    let mut want_body: Value =
        serde_json::from_str(EXPECTED_CAPABILITIES_UNAVAILABLE).expect("golden json");
    want_body["externalContributors"] = json!([
        {"id": "stateless-mcp", "available": true, "schemaVersion": 1}
    ]);
    let (status, native_body, _, _) = fixture.request("GET", true).await;
    assert_eq!(status, StatusCode::OK);
    let native = parse_body(&native_body);
    assert_eq!(native, want_body);
    assert_eq!(
        native["externalContributors"][0]["available"],
        json!(true),
        "external contributor should be available"
    );
    assert_eq!(native["encrypted"], json!(true));
    assert_eq!(
        tree(&root),
        baseline,
        "the capability probe created or removed files"
    );

    // HEAD is answered by the native route without a body.
    let (status, body, _, _) = fixture.request("HEAD", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

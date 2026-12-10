//! `GET /api/workspace/authority/retention/policy` through the production router.
//!
//! Reads and normalizes `.backup-authority-retention/policy.json` on every
//! request, pinned against the frozen 5.0.0 contract for missing, empty,
//! corrupt, falsy, truthy non-object, and field-level rejection cases.
//!
//! Also proves the read-only contract: the route never creates
//! `.backup-authority-retention/`, and `POST` (when unowned) fails closed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use tower::ServiceExt;

const TEST_TOKEN: &str = "authority-retention-route-token";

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

impl EnvGuard {
    fn set_extra(&mut self, name: &'static str, value: &str) {
        if !self.saved.iter().any(|(existing, _)| *existing == name) {
            self.saved.push((name, std::env::var(name).ok()));
        }
        if value.is_empty() {
            unsafe { std::env::remove_var(name) };
        } else {
            unsafe { std::env::set_var(name, value) };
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
        Self::new_with_mode("")
    }

    fn new_with_mode(mode: &str) -> Self {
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
            ("DEEPSEEK_RUNTIME_MODE", mode.to_string()),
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

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn policy_path(&self) -> PathBuf {
        self.root
            .path()
            .join(".backup-authority-retention")
            .join("policy.json")
    }

    fn write_policy(&self, raw: &str) {
        let path = self.policy_path();
        std::fs::create_dir_all(path.parent().expect("parent")).expect("policy dir");
        std::fs::write(path, raw).expect("policy write");
    }

    fn remove_policy(&self) {
        let _ = std::fs::remove_file(self.policy_path());
        let _ = std::fs::remove_dir(self.policy_path().parent().expect("parent"));
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        token: bool,
    ) -> (StatusCode, Vec<u8>, Option<String>, Option<String>) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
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
        let acam = header_value(header::ACCESS_CONTROL_ALLOW_METHODS);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec(), allow, acam)
    }
}

const DEFAULT_RETENTION_BODY: &str = r#"{"retentionPolicyVersion":1,"minimumGenerations":100,"minimumAgeDays":30,"keepMutationClasses":["authority-bootstrap","formal-truth-failure","security-event","target-change"],"checkpointInterval":10000}"#;

struct Case {
    name: &'static str,
    method: &'static str,
    /// The exact file content to store, or `None` to remove the file.
    stored: Option<&'static str>,
    token: bool,
    expected_status: u16,
    expected_body: &'static str,
    expected_allow: &'static str,
    expected_acam: &'static str,
}

/// Every stored shape with a distinct documented answer.
const CASES: &[Case] = &[
    Case {
        name: "missing-file",
        method: "GET",
        stored: None,
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "empty-object",
        method: "GET",
        stored: Some("{}"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "corrupt-json",
        method: "GET",
        stored: Some("not json"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "falsy-array",
        method: "GET",
        stored: Some("[]"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "falsy-string",
        method: "GET",
        stored: Some("\"\""),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "falsy-zero",
        method: "GET",
        stored: Some("0"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "falsy-null",
        method: "GET",
        stored: Some("null"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "falsy-false",
        method: "GET",
        stored: Some("false"),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "truthy-array",
        method: "GET",
        stored: Some("[1, 2]"),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Retention policy must be a JSON object","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "truthy-string",
        method: "GET",
        stored: Some("\"text\""),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Retention policy must be a JSON object","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "truthy-number",
        method: "GET",
        stored: Some("7"),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Retention policy must be a JSON object","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "truthy-true",
        method: "GET",
        stored: Some("true"),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Retention policy must be a JSON object","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "stored-values",
        method: "GET",
        stored: Some(
            r#"{"minimumGenerations": 7, "minimumAgeDays": 0, "keepMutationClasses": [" z ", "a", "a"], "checkpointInterval": 1}"#,
        ),
        token: true,
        expected_status: 200,
        expected_body: r#"{"retentionPolicyVersion":1,"minimumGenerations":7,"minimumAgeDays":0,"keepMutationClasses":["a","z"],"checkpointInterval":1}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "stored-empty-classes",
        method: "GET",
        stored: Some(r#"{"keepMutationClasses": []}"#),
        token: true,
        expected_status: 200,
        expected_body: r#"{"retentionPolicyVersion":1,"minimumGenerations":100,"minimumAgeDays":30,"keepMutationClasses":[],"checkpointInterval":10000}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "classes-coerced",
        method: "GET",
        stored: Some(r#"{"keepMutationClasses": ["b", "", null, 1, true, ["x"], {"k": "v"}]}"#),
        token: true,
        expected_status: 200,
        expected_body: r#"{"retentionPolicyVersion":1,"minimumGenerations":100,"minimumAgeDays":30,"keepMutationClasses":["1","None","True","['x']","b","{'k': 'v'}"],"checkpointInterval":10000}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-int",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": 2}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Unsupported retention policy version: 2","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-string",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": "1"}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Unsupported retention policy version: 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-null",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": null}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Unsupported retention policy version: None","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-false",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": false}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"Unsupported retention policy version: False","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-float",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": 1.0}"#),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-version-true",
        method: "GET",
        stored: Some(r#"{"retentionPolicyVersion": true}"#),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-generations-bool",
        method: "GET",
        stored: Some(r#"{"minimumGenerations": true}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"minimumGenerations must be an integer >= 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-generations-zero",
        method: "GET",
        stored: Some(r#"{"minimumGenerations": 0}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"minimumGenerations must be an integer >= 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-generations-float",
        method: "GET",
        stored: Some(r#"{"minimumGenerations": 1.0}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"minimumGenerations must be an integer >= 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-generations-null",
        method: "GET",
        stored: Some(r#"{"minimumGenerations": null}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"minimumGenerations must be an integer >= 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-age-negative",
        method: "GET",
        stored: Some(r#"{"minimumAgeDays": -1}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"minimumAgeDays must be an integer >= 0","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-interval-zero",
        method: "GET",
        stored: Some(r#"{"checkpointInterval": 0}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"checkpointInterval must be an integer >= 1","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-classes-string",
        method: "GET",
        stored: Some(r#"{"keepMutationClasses": "x"}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"keepMutationClasses must be a list of strings","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "bad-classes-null",
        method: "GET",
        stored: Some(r#"{"keepMutationClasses": null}"#),
        token: true,
        expected_status: 400,
        expected_body: r#"{"error":"keepMutationClasses must be a list of strings","code":"invalid_payload"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "unknown-keys-ignored",
        method: "GET",
        stored: Some(r#"{"unknownKey": 1}"#),
        token: true,
        expected_status: 200,
        expected_body: DEFAULT_RETENTION_BODY,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "put-method-not-allowed",
        method: "PUT",
        stored: Some("{}"),
        token: true,
        expected_status: 405,
        expected_body: r#"{"detail":"Method Not Allowed"}"#,
        expected_allow: "OPTIONS",
        expected_acam: "",
    },
    Case {
        name: "options-global",
        method: "OPTIONS",
        stored: Some("{}"),
        token: true,
        expected_status: 204,
        expected_body: "",
        expected_allow: "",
        expected_acam: "GET, POST, PATCH, DELETE, OPTIONS",
    },
    Case {
        name: "no-token",
        method: "GET",
        stored: Some("{}"),
        token: false,
        expected_status: 401,
        expected_body: r#"{"error":"Auth required","code":"unauthorized"}"#,
        expected_allow: "",
        expected_acam: "",
    },
];

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap_or_default()
}

#[tokio::test]
async fn authorization_retention_policy_matches_the_oracle() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();

    for case in CASES {
        match case.stored {
            Some(raw) => fixture.write_policy(raw),
            None => fixture.remove_policy(),
        }
        let (status, body, allow, acam) =
            fixture.request(case.method, POLICY_URI, case.token).await;
        assert_eq!(
            status.as_u16(),
            case.expected_status,
            "{}: {}",
            case.name,
            body_text(&body)
        );
        assert_eq!(body_text(&body), case.expected_body, "{}: body", case.name);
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
    fixture.remove_policy();
    let (status, body, _, _) = fixture.request("HEAD", POLICY_URI, true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

/// The route only reads. A workspace with no retention directory keeps none.
#[tokio::test]
async fn authorization_retention_policy_is_read_only() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let directory = fixture.path().join(".backup-authority-retention");

    let (status, body, _, _) = fixture.request("GET", POLICY_URI, true).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(
        !directory.exists(),
        "the read-only route created the retention directory"
    );

    // A stored policy is answered without being rewritten: the bytes and the
    // directory listing are unchanged afterwards.
    let raw = r#"{"minimumGenerations": 3, "keepMutationClasses": [" z ", "a"]}"#;
    fixture.write_policy(raw);
    let before = body_text(&std::fs::read(fixture.policy_path()).expect("policy"));
    let (status, body, _, _) = fixture.request("GET", POLICY_URI, true).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        body_text(&std::fs::read(fixture.policy_path()).expect("policy")),
        before,
        "the read-only route rewrote the policy file"
    );
    assert_eq!(
        body_text(&body),
        r#"{"retentionPolicyVersion":1,"minimumGenerations":3,"minimumAgeDays":30,"keepMutationClasses":["a","z"],"checkpointInterval":10000}"#
    );
}

const POLICY_URI: &str = "/api/workspace/authority/retention/policy";

#[cfg(test)]
mod s3_authority_tests {
    use super::*;
    use axum::body::to_bytes;
    use deepseek_policy::authority_retention::{
        AUTHORITY_SCHEMA, REASON_ACTIVE_RESTORE_SESSION, REASON_CROSS_REPLICA_FORK,
        REASON_INSUFFICIENT_HISTORY, REASON_REPLICA_LAG, REASON_UNKNOWN_MUTATION_TYPE,
        STATE_COMMITTED, STATE_READY, compute_checkpoint_digest, compute_payload_digest,
    };
    use rusqlite::Connection;
    use serde_json::{Map, Value, json};

    async fn call_json(
        fix: &Fixture,
        method: &str,
        uri: &str,
        payload: Option<Value>,
        auth: bool,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1");
        let raw_body = match payload {
            Some(v) => {
                let bytes = serde_json::to_vec(&v).unwrap();
                builder = builder
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, bytes.len().to_string());
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        if auth {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        }
        let resp = fix
            .app
            .clone()
            .oneshot(builder.body(raw_body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, parsed)
    }

    fn make_checkpoint(generation: i64, prev: Option<&str>) -> Value {
        let mut map = Map::new();
        map.insert("schema".to_string(), json!(AUTHORITY_SCHEMA));
        map.insert("authorityGeneration".to_string(), json!(generation));
        map.insert(
            "previousDigest".to_string(),
            prev.map(|s| json!(s)).unwrap_or(Value::Null),
        );
        map.insert("kind".to_string(), json!("policy-update"));
        let p_digest = compute_payload_digest(&map);
        map.insert("payloadDigest".to_string(), json!(p_digest));
        let digest = compute_checkpoint_digest(&map);
        map.insert("digest".to_string(), json!(digest));
        Value::Object(map)
    }

    fn seed_control_history(
        root: &Path,
        count: i64,
        special_at: Option<(i64, &str)>,
    ) -> Vec<Value> {
        let dir = root.join(".backup-control");
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("control.sqlite3")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS control_authority_head (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                authority_generation INTEGER NOT NULL,
                authority_digest TEXT NOT NULL,
                previous_digest TEXT,
                payload_digest TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS control_authority_mutations (
                mutation_id TEXT PRIMARY KEY,
                authority_generation INTEGER NOT NULL,
                authority_digest TEXT NOT NULL,
                kind TEXT NOT NULL,
                checkpoint_json TEXT,
                state TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );",
        )
        .unwrap();

        let mut prev: Option<String> = None;
        let mut items = Vec::new();
        for generation in 1..=count {
            let ckpt = make_checkpoint(generation, prev.as_deref());
            let dig = ckpt["digest"].as_str().unwrap().to_string();
            let kind = match special_at {
                Some((g, k)) if g == generation => k,
                _ => "policy-update",
            };
            conn.execute(
                "INSERT INTO control_authority_mutations(
                    mutation_id, authority_generation, authority_digest, kind, checkpoint_json, state, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'durable', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    format!("mut_{generation:04}"),
                    generation,
                    dig,
                    kind,
                    serde_json::to_string(&ckpt).unwrap(),
                ],
            )
            .unwrap();
            prev = Some(dig);
            items.push(ckpt);
        }
        let head = items.last().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO control_authority_head(
                id, authority_generation, authority_digest, previous_digest, payload_digest, updated_at
             ) VALUES (1, ?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z')",
            rusqlite::params![
                count,
                head["digest"].as_str().unwrap(),
                head["previousDigest"].as_str(),
                head["payloadDigest"].as_str().unwrap(),
            ],
        )
        .unwrap();
        items
    }

    #[tokio::test]
    async fn s3_read_routes_are_read_only_and_enforce_method_guards() {
        let _lock = EnvLock::acquire();
        let fix = Fixture::new();

        // Method guards
        let (snap_post, _) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/history-snapshot",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(snap_post, StatusCode::NOT_FOUND);
        let (snap_put, _) = call_json(
            &fix,
            "PUT",
            "/api/workspace/authority/history-snapshot",
            None,
            true,
        )
        .await;
        assert_eq!(snap_put, StatusCode::METHOD_NOT_ALLOWED);
        for post_uri in [
            "/api/workspace/authority/retention/explain",
            "/api/workspace/authority/retention/plan",
            "/api/workspace/authority/retention/compact",
        ] {
            let (get_s, _) = call_json(&fix, "GET", post_uri, None, true).await;
            assert_eq!(get_s, StatusCode::NOT_FOUND);
            let (opt_s, _) = call_json(&fix, "OPTIONS", post_uri, None, true).await;
            assert_eq!(opt_s, StatusCode::NO_CONTENT);
        }

        // Empty workspace snapshot & explain match Python oracle without creating files
        let (snap_s, snap_b) = call_json(
            &fix,
            "GET",
            "/api/workspace/authority/history-snapshot",
            None,
            true,
        )
        .await;
        assert_eq!(snap_s, StatusCode::OK);
        assert_eq!(snap_b["currentGeneration"], 0);
        assert_eq!(snap_b["status"], "BLOCKED");
        assert_eq!(
            snap_b["explanation"]["reasons"][0]["code"],
            REASON_INSUFFICIENT_HISTORY
        );
        assert!(!fix.path().join(".backup-control").exists());
        assert!(!fix.path().join(".backup-authority-retention").exists());

        let (exp_s, exp_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/explain",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(exp_s, StatusCode::OK);
        assert_eq!(exp_b["allowed"], false);

        let (plan_s, plan_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/plan",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(plan_s, StatusCode::OK);
        assert_eq!(plan_b["allowed"], false);
        assert!(
            plan_b["planId"]
                .as_str()
                .unwrap_or("")
                .starts_with("ret_plan_")
        );
    }

    #[tokio::test]
    async fn s3_write_routes_refuse_in_default_mode_without_creating_files() {
        let _lock = EnvLock::acquire();
        let fix = Fixture::new();
        let (post_pol_s, post_pol_b) = call_json(
            &fix,
            "POST",
            POLICY_URI,
            Some(json!({"minimumGenerations": 25})),
            true,
        )
        .await;
        assert_eq!(post_pol_s, StatusCode::CONFLICT);
        assert_eq!(
            post_pol_b["code"],
            "NATIVE_AUTHORITY_RETENTION_WRITE_NOT_OWNED"
        );
        assert!(!fix.path().join(".backup-authority-retention").exists());

        // Validation still runs first
        let (bad_pol_s, _) = call_json(
            &fix,
            "POST",
            POLICY_URI,
            Some(json!({"minimumGenerations": 0})),
            true,
        )
        .await;
        assert_eq!(bad_pol_s, StatusCode::BAD_REQUEST);

        let (comp_s, comp_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/compact",
            Some(json!({"dryRun": true})),
            true,
        )
        .await;
        assert_eq!(comp_s, StatusCode::CONFLICT);
        assert_eq!(comp_b["code"], "NATIVE_AUTHORITY_RETENTION_WRITE_NOT_OWNED");
    }

    #[tokio::test]
    async fn s3_policy_plan_and_compact_lifecycle_under_python_disabled() {
        let _lock = EnvLock::acquire();
        let fix = Fixture::new_with_mode("python_disabled");
        let _items = seed_control_history(fix.path(), 120, Some((10, "target-change")));

        let (pol_s, pol_b) = call_json(
            &fix,
            "POST",
            POLICY_URI,
            Some(json!({"minimumGenerations": 100})),
            true,
        )
        .await;
        assert_eq!(pol_s, StatusCode::OK);
        assert_eq!(pol_b["minimumGenerations"], 100);
        assert!(fix.policy_path().is_file());

        let (plan_s, plan_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/plan",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(plan_s, StatusCode::OK);
        assert_eq!(plan_b["allowed"], true);
        assert_eq!(plan_b["targetCheckpointGeneration"], 20);
        assert_eq!(plan_b["retainedSpecialGenerations"], json!([10]));
        assert_eq!(
            plan_b["eligiblePruneGenerations"].as_array().unwrap().len(),
            19
        );

        let (dry_s, dry_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/compact",
            Some(json!({"dryRun": true})),
            true,
        )
        .await;
        assert_eq!(dry_s, StatusCode::OK);
        assert_eq!(dry_b["state"], STATE_READY);
        assert_eq!(dry_b["dryRun"], true);
        assert!(
            !fix.path()
                .join(".backup-authority-retention/checkpoints")
                .exists()
        );

        let (live_s, live_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/compact",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(live_s, StatusCode::OK);
        assert_eq!(live_b["state"], STATE_COMMITTED);
        assert_eq!(live_b["prunedGenerationsCount"], 19);
        assert!(
            fix.path()
                .join(".backup-authority-retention/checkpoints/0000000000000020.json")
                .is_file()
        );

        let (snap_s, snap_b) = call_json(
            &fix,
            "GET",
            "/api/workspace/authority/history-snapshot",
            None,
            true,
        )
        .await;
        assert_eq!(snap_s, StatusCode::OK);
        assert_eq!(snap_b["totalHistoryCount"], 101);
        assert_eq!(snap_b["oldestRetainedGeneration"], 10);
        assert_eq!(snap_b["checkpointGeneration"], 20);
    }

    #[tokio::test]
    async fn s3_explain_blocks_active_restore_unknown_kind_lag_and_fork() {
        let _lock = EnvLock::acquire();
        let mut fix = Fixture::new_with_mode("python_disabled");
        let _items = seed_control_history(fix.path(), 120, Some((15, "mystery-kind")));

        // Active restore session + unknown kind
        let restore_dir = fix.path().join(".restore-staging/res_active");
        std::fs::create_dir_all(&restore_dir).unwrap();
        std::fs::write(
            restore_dir.join("remote-fetch.json"),
            json!({"restoreId": "res_active", "phase": "fetching"}).to_string(),
        )
        .unwrap();

        let (exp_s, exp_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/explain",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(exp_s, StatusCode::OK);
        assert_eq!(exp_b["allowed"], false);
        let codes: Vec<&str> = exp_b["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(codes.contains(&REASON_ACTIVE_RESTORE_SESSION));
        assert!(codes.contains(&REASON_UNKNOWN_MUTATION_TYPE));

        // Replica lag / fork via DEEPSEEK_CONTROL_AUTHORITY_ANCHOR_ROOTS (env guard inside test scope)
        let rep = tempfile::tempdir().unwrap();
        let ckpts = rep.path().join("control/authority/checkpoints");
        std::fs::create_dir_all(&ckpts).unwrap();
        let forged = make_checkpoint(2, Some(&"f".repeat(64)));
        std::fs::write(ckpts.join("0000000000000002.json"), forged.to_string()).unwrap();
        std::fs::write(
            rep.path().join("control/authority/head.json"),
            json!({"authorityGeneration": 50, "digest": forged["digest"]}).to_string(),
        )
        .unwrap();
        fix._env.set_extra(
            "DEEPSEEK_CONTROL_AUTHORITY_ANCHOR_ROOTS",
            rep.path().to_str().unwrap(),
        );
        let (rep_s, rep_b) = call_json(
            &fix,
            "POST",
            "/api/workspace/authority/retention/explain",
            Some(json!({})),
            true,
        )
        .await;
        assert_eq!(rep_s, StatusCode::OK);
        let rep_codes: Vec<&str> = rep_b["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(rep_codes.contains(&REASON_REPLICA_LAG));
        assert!(rep_codes.contains(&REASON_CROSS_REPLICA_FORK));
    }
}

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use deepseek_stateless_mcp::http::{AppState, ServiceConfig, router};
use deepseek_stateless_mcp::model::{
    BackupCapabilities, BackupFence, CreateTaskInput, RestoreJournal, RestorePhase, TaskArguments,
    TaskOutcome, TaskStatus, hex_encode,
};
use deepseek_stateless_mcp::store::TaskBackend;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("deepseek-smcp-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(1_700_000_000_000)
}

fn build_app(
    workspace_root: PathBuf,
    auth_token: Option<&str>,
    internal_backup_token: Option<&str>,
) -> (Arc<TaskBackend>, Router) {
    let store = Arc::new(TaskBackend::memory());
    let config = ServiceConfig {
        instance_id: "inst-test-a".to_string(),
        workspace_root,
        allowed_hosts: vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ],
        auth_token: auth_token.map(str::to_string),
        internal_backup_token: internal_backup_token.map(str::to_string),
        durable_task_state: TaskBackend::advertised_durable_task_state(false).to_string(),
        max_output_bytes: 8_192,
        task_timeout_seconds: 30,
        lease_ms: 30_000,
    };
    let app = router(AppState {
        store: Arc::clone(&store),
        config,
    });
    (store, app)
}

async fn send(
    app: Router,
    method: Method,
    uri: &str,
    host: Option<&str>,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(host_val) = host {
        builder = builder.header(header::HOST, host_val);
    }
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    for (name, val) in extra_headers {
        builder = builder.header(*name, *val);
    }
    let req = match body {
        Some(bytes) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(bytes))
            .expect("build request with body"),
        None => builder.body(Body::empty()).expect("build empty request"),
    };
    let response = app.oneshot(req).await.expect("oneshot response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body")
        .to_vec();
    (status, bytes)
}

async fn call_mcp(app: Router, bearer: Option<&str>, payload: Value) -> (StatusCode, Value) {
    let (status, bytes) = send(
        app,
        Method::POST,
        "/mcp",
        Some("localhost:8080"),
        bearer,
        &[],
        Some(serde_json::to_vec(&payload).expect("serialize mcp payload")),
    )
    .await;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("parse json response")
    };
    (status, body)
}

fn tool_result_text_json(resp: &Value) -> Value {
    assert_ne!(
        resp["result"]["isError"],
        json!(true),
        "unexpected error: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text payload");
    serde_json::from_str(text).expect("parse inner tool json")
}

#[tokio::test]
async fn gates_health_readiness_instance_and_not_found() {
    let ws = TempWorkspace::new("gates");
    let (_, app) = build_app(ws.path().to_path_buf(), Some("mcp-secret"), None);

    // Missing Host -> 403
    let (status, body) = send(app.clone(), Method::GET, "/healthz", None, None, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("forbidden host"));

    // Disallowed Host -> 403
    let (status, _) = send(
        app.clone(),
        Method::GET,
        "/healthz",
        Some("evil.example:8080"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // IPv6 bracketed allowed host -> 200
    let (status, body) = send(
        app.clone(),
        Method::GET,
        "/healthz",
        Some("[::1]:8080"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("healthz json");
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["instanceId"], "inst-test-a");

    // Readyz + Instance + NotFound
    let (status, body) = send(
        app.clone(),
        Method::GET,
        "/readyz",
        Some("127.0.0.1:8080"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("readyz json");
    assert_eq!(parsed["status"], "ready");

    let (status, body) = send(
        app.clone(),
        Method::GET,
        "/instance",
        Some("localhost"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("instance json");
    assert_eq!(parsed["instanceId"], "inst-test-a");
    assert_eq!(parsed["clientSessionState"], "none");

    let (status, _) = send(
        app.clone(),
        Method::GET,
        "/does-not-exist",
        Some("localhost"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Missing internal token disables internal routes with 404
    let (status, _) = send(
        app.clone(),
        Method::GET,
        "/internal/backups/capabilities",
        Some("localhost"),
        Some("anything"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // MCP auth failures -> 401 with WWW-Authenticate
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .body(Body::from("{}"))
        .expect("build unauth req");
    let resp = app.oneshot(req).await.expect("unauth resp");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn mcp_protocol_and_all_tools_cover_happy_and_error_paths() {
    let ws = TempWorkspace::new("mcp-tools");
    fs::create_dir_all(ws.path().join("src")).expect("create src dir");
    fs::write(
        ws.path().join("src").join("sample.rs"),
        "fn helper() {\n    // StatelessMarkerFoundHere\n}\n",
    )
    .expect("write searchable file");

    let (store, app) = build_app(ws.path().to_path_buf(), Some("mcp-secret"), None);

    // Non-UTF-8 & invalid JSON -> -32700 parse error
    let (status, bytes) = send(
        app.clone(),
        Method::POST,
        "/mcp",
        Some("localhost"),
        Some("mcp-secret"),
        &[],
        Some(vec![0xff, 0xfe]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&bytes).expect("parse err");
    assert_eq!(parsed["error"]["code"], -32700);

    let (status, bytes) = send(
        app.clone(),
        Method::POST,
        "/mcp",
        Some("localhost"),
        Some("mcp-secret"),
        &[],
        Some(b"{bad json".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&bytes).expect("parse err 2");
    assert_eq!(parsed["error"]["code"], -32700);

    // Notification (no id) -> 202 Accepted
    let (status, body) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, Value::Null);

    // Invalid jsonrpc version & unknown method
    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32600);

    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 2, "method": "unknown/method"}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32601);

    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
    )
    .await;
    assert_eq!(resp["result"], json!({}));

    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 4, "method": "initialize"}),
    )
    .await;
    assert!(resp["result"]["capabilities"]["tools"].is_object());

    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"}),
    )
    .await;
    assert_eq!(resp["result"]["tools"].as_array().map(Vec::len), Some(5));

    // Unknown tool
    let (_, resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "no_such_tool", "arguments": {}}}),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(true));

    // start_test_run error cases
    for args in [
        json!({"idempotencyKey": "short", "target": "tests/a.py"}),
        json!({"idempotencyKey": "long-enough-key-1", "target": ""}),
        json!({"idempotencyKey": "long-enough-key-2", "target": "tests/a.py", "timeoutSeconds": 0}),
        json!({"idempotencyKey": "long-enough-key-3", "target": "tests/a.py", "timeoutSeconds": 3601}),
    ] {
        let (_, err_resp) = call_mcp(
            app.clone(),
            Some("mcp-secret"),
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "start_test_run", "arguments": args}}),
        )
        .await;
        assert_eq!(err_resp["result"]["isError"], json!(true));
    }

    // Valid start_test_run + deduplicated replay + conflicting key error
    let (_, start_resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "start_test_run",
                "arguments": {
                    "idempotencyKey": "mcp-http-routes-task-1",
                    "target": "tests/test_mcp.py",
                    "keyword": "smoke",
                    "markers": "not slow",
                    "timeoutSeconds": 45
                }
            }
        }),
    )
    .await;
    let start_data = tool_result_text_json(&start_resp);
    let task_id = start_data["taskId"].as_str().expect("taskId").to_string();
    assert_eq!(start_data["deduplicated"], json!(false));

    let (_, replay_resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "start_test_run",
                "arguments": {
                    "idempotencyKey": "mcp-http-routes-task-1",
                    "target": "tests/other.py",
                    "timeoutSeconds": 45
                }
            }
        }),
    )
    .await;
    assert_eq!(replay_resp["result"]["isError"], json!(true));

    // get_task missing vs existing
    let (_, missing_task) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "get_task", "arguments": {"taskId": "missing-id"}}}),
    )
    .await;
    assert_eq!(missing_task["result"]["isError"], json!(true));

    let (_, found_task) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "get_task", "arguments": {"taskId": task_id}}}),
    )
    .await;
    assert_eq!(tool_result_text_json(&found_task)["status"], "queued");

    // Claim + heartbeat + complete via store so query_logs reads stdout & stderr
    let t0 = now_millis() + 5;
    let claimed = store
        .claim("inst-worker-1", t0, 30_000)
        .expect("claim ok")
        .expect("task claimed");
    assert_eq!(claimed.id, task_id);
    assert!(
        store
            .heartbeat(&task_id, "inst-worker-1", t0 + 100, 30_000)
            .expect("heartbeat ok")
    );
    let done = store
        .complete(
            &task_id,
            "inst-worker-1",
            TaskOutcome {
                stdout: "alpha pass line\nbeta second line\n".to_string(),
                stderr: "gamma warn line\n".to_string(),
                exit_code: Some(0),
                error: None,
            },
            t0 + 200,
        )
        .expect("complete ok")
        .expect("completed task");
    assert_eq!(done.status, TaskStatus::Succeeded);

    // query_logs all / stdout / stderr / contains / errors
    let (_, logs_all) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {"name": "query_logs", "arguments": {"taskId": task_id, "stream": "all", "maxLines": 10}}
        }),
    )
    .await;
    let logs_json = tool_result_text_json(&logs_all);
    assert_eq!(logs_json["lines"].as_array().map(Vec::len), Some(3));
    assert_eq!(logs_json["truncated"], json!(false));

    let (_, logs_filtered) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {"name": "query_logs", "arguments": {"taskId": task_id, "stream": "stderr", "contains": "gamma", "maxLines": 1}}
        }),
    )
    .await;
    let logs_filtered_json = tool_result_text_json(&logs_filtered);
    assert_eq!(
        logs_filtered_json["lines"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(logs_filtered_json["truncated"], json!(true));

    let (_, logs_err) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "query_logs", "arguments": {"taskId": task_id, "maxLines": 0}}}),
    )
    .await;
    assert_eq!(logs_err["result"]["isError"], json!(true));

    // code_search error cases + valid call (handles systems with or without rg binary)
    for bad_args in [
        json!({"query": "StatelessMarkerFoundHere", "path": ""}),
        json!({"query": "StatelessMarkerFoundHere", "maxResults": 0}),
        json!({"query": "StatelessMarkerFoundHere", "path": "../outside"}),
    ] {
        let (_, bad_search) = call_mcp(
            app.clone(),
            Some("mcp-secret"),
            json!({"jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": {"name": "code_search", "arguments": bad_args}}),
        )
        .await;
        assert_eq!(bad_search["result"]["isError"], json!(true));
    }

    let (_, search_resp) = call_mcp(
        app.clone(),
        Some("mcp-secret"),
        json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {"name": "code_search", "arguments": {"query": "StatelessMarkerFoundHere", "path": "src", "glob": "*.rs", "maxResults": 5}}
        }),
    )
    .await;
    if search_resp["result"]["isError"] != json!(true) {
        let search_data = tool_result_text_json(&search_resp);
        assert!(
            !search_data["matches"]
                .as_array()
                .expect("matches array")
                .is_empty()
        );
    }
}

#[tokio::test]
async fn internal_backup_and_full_restore_lifecycle() {
    let ws_src = TempWorkspace::new("backup-src");
    let (src_store, src_app) = build_app(ws_src.path().to_path_buf(), None, Some("bk-secret"));

    // Populate completed + running tasks in source store
    let base_now = now_millis();
    let created_done = src_store
        .create_or_get(CreateTaskInput {
            idempotency_key: "backup-src-completed-1".to_string(),
            arguments: TaskArguments {
                target: "tests/test_a.py".to_string(),
                keyword: None,
                markers: None,
                timeout_seconds: 60,
            },
            now: base_now,
        })
        .expect("create done task");
    let _ = src_store
        .claim("inst-test-a", base_now + 1, 30_000)
        .expect("claim done task");
    let done = src_store
        .complete(
            &created_done.task.id,
            "inst-test-a",
            TaskOutcome {
                stdout: "ok\n".to_string(),
                stderr: String::new(),
                exit_code: Some(0),
                error: None,
            },
            base_now + 2,
        )
        .expect("complete done task")
        .expect("completed task");

    let _created_running = src_store
        .create_or_get(CreateTaskInput {
            idempotency_key: "backup-src-running-2".to_string(),
            arguments: TaskArguments {
                target: "tests/test_b.py".to_string(),
                keyword: Some("k".to_string()),
                markers: None,
                timeout_seconds: 60,
            },
            now: base_now + 3,
        })
        .expect("create running task");
    let _ = src_store
        .claim("inst-test-a", base_now + 4, 30_000)
        .expect("claim running task");

    // Auth error + capabilities
    let (status, _) = send(
        src_app.clone(),
        Method::GET,
        "/internal/backups/capabilities",
        Some("localhost"),
        Some("wrong-token"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(
        src_app.clone(),
        Method::GET,
        "/internal/backups/capabilities",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let caps: BackupCapabilities = serde_json::from_slice(&body).expect("caps");
    assert!(caps.available);

    // prepare_backup invalid inputs
    for bad_body in [
        b"{bad".to_vec(),
        br#"{"other":1}"#.to_vec(),
        br#"{"backupId":"short"}"#.to_vec(),
    ] {
        let (status, _) = send(
            src_app.clone(),
            Method::POST,
            "/internal/backups/prepare",
            Some("localhost"),
            Some("bk-secret"),
            &[],
            Some(bad_body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    let (status, body) = send(
        src_app.clone(),
        Method::POST,
        "/internal/backups/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        Some(br#"{"backupId":"backup-full-0001"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fence: BackupFence = serde_json::from_slice(&body).expect("fence");
    assert_eq!(fence.backup_id, "backup-full-0001");

    // stream & release backup
    let (status, snapshot_bytes) = send(
        src_app.clone(),
        Method::GET,
        "/internal/backups/backup-full-0001/stream",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!snapshot_bytes.is_empty());

    let (status, _) = send(
        src_app.clone(),
        Method::POST,
        "/internal/backups/backup-full-0001/release",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let snapshot_sha = hex_encode(&Sha256::digest(&snapshot_bytes));

    // Destination store: pre-seed identical completed task to cover skip/conflict branches
    let ws_dst = TempWorkspace::new("restore-dst");
    let (dst_store, dst_app) = build_app(ws_dst.path().to_path_buf(), None, Some("bk-secret"));
    if let TaskBackend::Memory(mem) = dst_store.as_ref() {
        mem.testing_replace_task(done);
    }

    // restore_status not found -> 404
    let (status, _) = send(
        dst_app.clone(),
        Method::GET,
        "/internal/restores/rst-missing",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // prepare_restore error matrix: missing header, short digest, invalid utf-8, sha mismatch
    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-bad-1/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        Some(snapshot_bytes.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-bad-2/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[("x-transaction-digest", "short")],
        Some(snapshot_bytes.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-bad-3/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[("x-transaction-digest", "tx-digest-00000001")],
        Some(vec![0xff, 0xfe]),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-bad-4/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[
            ("x-transaction-digest", "tx-digest-00000001"),
            ("x-content-sha256", "deadbeef"),
        ],
        Some(snapshot_bytes.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Prepare + abort cycle
    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-abort-1/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[("x-transaction-digest", "tx-digest-abort-0001")],
        Some(snapshot_bytes.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-abort-1/abort",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let aborted: RestoreJournal = serde_json::from_slice(&body).expect("aborted journal");
    assert_eq!(aborted.phase, RestorePhase::RolledBack);

    // Full prepare -> commit-intent -> commit -> complete -> status lifecycle
    let tx_digest = "tx-digest-full-0001";
    let (status, body) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-full-1/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[
            ("x-transaction-digest", tx_digest),
            ("x-content-sha256", &snapshot_sha),
        ],
        Some(snapshot_bytes),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prepared: RestoreJournal = serde_json::from_slice(&body).expect("prepared journal");
    assert_eq!(prepared.phase, RestorePhase::Prepared);
    assert_eq!(prepared.records, 1);
    assert_eq!(prepared.imported, 1);
    assert_eq!(prepared.skipped, 1);
    assert_eq!(prepared.interrupted, 1);

    // Bad commit-intent payloads fail with conflict
    for bad in [b"{bad".to_vec(), br#"{"other":1}"#.to_vec()] {
        let (status, _) = send(
            dst_app.clone(),
            Method::POST,
            "/internal/restores/rst-full-1/commit-intent",
            Some("localhost"),
            Some("bk-secret"),
            &[],
            Some(bad),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    let tx_body = json!({"transactionDigest": tx_digest})
        .to_string()
        .into_bytes();
    let (status, body) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-full-1/commit-intent",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        Some(tx_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let committed_intent: RestoreJournal = serde_json::from_slice(&body).expect("commit-intent");
    assert_eq!(committed_intent.phase, RestorePhase::CommitIntent);

    let (status, body) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-full-1/commit",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        Some(tx_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let committed: RestoreJournal = serde_json::from_slice(&body).expect("committed");
    assert_eq!(committed.phase, RestorePhase::CommittedPendingComplete);

    // While restore is fenced (CommittedPendingComplete), backup writes return Locked
    let (status, _) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/backups/prepare",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        Some(br#"{"backupId":"backup-during-fence"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED);

    let (status, body) = send(
        dst_app.clone(),
        Method::POST,
        "/internal/restores/rst-full-1/complete",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let completed: RestoreJournal = serde_json::from_slice(&body).expect("completed");
    assert_eq!(completed.phase, RestorePhase::Complete);

    let (status, body) = send(
        dst_app,
        Method::GET,
        "/internal/restores/rst-full-1",
        Some("localhost"),
        Some("bk-secret"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fetched: RestoreJournal = serde_json::from_slice(&body).expect("fetched");
    assert_eq!(fetched.phase, RestorePhase::Complete);
    if let TaskBackend::Memory(mem) = dst_store.as_ref() {
        assert!(mem.task_count() >= 2);
    }
}

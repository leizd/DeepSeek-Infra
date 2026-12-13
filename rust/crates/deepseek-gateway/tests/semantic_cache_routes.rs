//! `GET /api/semantic-cache/status` integration tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

const TEST_TOKEN: &str = "semantic-cache-test-token";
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

fn build_app(root: &std::path::Path, static_root: &std::path::Path) -> axum::Router {
    let ui = static_root.join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "<main>ui</main>").unwrap();
    let _ = root;
    create_production_app(static_root).unwrap()
}

async fn call_status(app: &axum::Router, method: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri("/api/semantic-cache/status")
        .header("host", "127.0.0.1");
    if let Some(bearer) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 32_768).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

#[tokio::test]
async fn semantic_cache_status_reads_defaults_without_creating_db() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("SEMANTIC_CACHE_ENABLED", "1".to_string()),
        ("SEMANTIC_CACHE_VERSION", String::new()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "hash".to_string()),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", String::new()),
    ]);
    let app = build_app(root.path(), static_root.path());

    let (unauth, _) = call_status(&app, "GET", None).await;
    assert_eq!(unauth, StatusCode::UNAUTHORIZED);

    let (status, body) = call_status(&app, "GET", Some(TEST_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["semanticCache"]["enabled"], true);
    assert_eq!(body["semanticCache"]["items"], 0);
    assert_eq!(body["semanticCache"]["hits"], 0);
    assert_eq!(body["semanticCache"]["embeddingProvider"], "hash");
    assert_eq!(body["semanticCache"]["embeddingDimensions"], 128);
    assert_eq!(body["semanticCache"]["cacheVersion"], "1:hash:128");
    assert_eq!(body["semanticCache"]["lastError"], "");
    assert!(!root.path().join(".semantic-cache").exists());

    let (head_status, head_body) = call_status(&app, "HEAD", Some(TEST_TOKEN)).await;
    assert_eq!(head_status, StatusCode::OK);
    assert_eq!(head_body, Value::Null);

    let (post_status, _) = call_status(&app, "POST", Some(TEST_TOKEN)).await;
    assert_eq!(post_status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn semantic_cache_status_aggregates_sqlite_counts_and_onnx_fallback() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let cache_dir = root.path().join(".semantic-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let db_path = cache_dir.join("cache.sqlite3");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE semantic_cache_items (id TEXT PRIMARY KEY, hit_count INTEGER NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO semantic_cache_items (id, hit_count) VALUES ('a', 3), ('b', 4)",
            [],
        )
        .unwrap();
    }
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("SEMANTIC_CACHE_ENABLED", "true".to_string()),
        ("SEMANTIC_CACHE_VERSION", "v9".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "onnx".to_string()),
        (
            "LOCAL_RAG_ONNX_MODEL_PATH",
            root.path()
                .join("missing.onnx")
                .to_string_lossy()
                .into_owned(),
        ),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", "256".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());

    let (status, body) = call_status(&app, "GET", Some(TEST_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["semanticCache"]["items"], 2);
    assert_eq!(body["semanticCache"]["hits"], 7);
    assert_eq!(body["semanticCache"]["embeddingProvider"], "hash");
    assert_eq!(body["semanticCache"]["embeddingDimensions"], 256);
    assert_eq!(body["semanticCache"]["cacheVersion"], "v9:hash:256");
    assert!(
        body["semanticCache"]["lastError"]
            .as_str()
            .unwrap()
            .contains("LOCAL_RAG_ONNX_MODEL_PATH")
    );
}

async fn post_action(
    app: &axum::Router,
    token: Option<&str>,
    payload: Value,
) -> (StatusCode, Value) {
    let bytes = serde_json::to_vec(&payload).unwrap();
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/semantic-cache")
        .header("host", "127.0.0.1")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, bytes.len().to_string());
    if let Some(bearer) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), 32_768).await.unwrap();
    let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn semantic_cache_post_action_supports_status_and_python_disabled_clear() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let cache_dir = root.path().join(".semantic-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let db_path = cache_dir.join("cache.sqlite3");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE semantic_cache_items (id TEXT PRIMARY KEY, hit_count INTEGER NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO semantic_cache_items (id, hit_count) VALUES ('k1', 5)",
            [],
        )
        .unwrap();
    }
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("SEMANTIC_CACHE_ENABLED", "1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", "shadow".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());

    let (status_ok, status_body) = post_action(
        &app,
        Some(TEST_TOKEN),
        serde_json::json!({"action": "status"}),
    )
    .await;
    assert_eq!(status_ok, StatusCode::OK);
    assert_eq!(status_body["ok"], true);
    assert_eq!(status_body["semanticCache"]["items"], 1);

    // Non-native-authoritative mode must refuse clearing Python's cache SQLite DB.
    let (refused, refused_body) = post_action(
        &app,
        Some(TEST_TOKEN),
        serde_json::json!({"action": "clear"}),
    )
    .await;
    assert_eq!(refused, StatusCode::CONFLICT);
    assert_eq!(
        refused_body["code"],
        "NATIVE_SEMANTIC_CACHE_WRITE_NOT_OWNED"
    );

    // In python_disabled mode, clear succeeds and empties semantic_cache_items.
    unsafe { std::env::set_var("DEEPSEEK_RUNTIME_MODE", "python_disabled") };
    let (cleared, cleared_body) = post_action(
        &app,
        Some(TEST_TOKEN),
        serde_json::json!({"action": "clear"}),
    )
    .await;
    assert_eq!(cleared, StatusCode::OK);
    assert_eq!(cleared_body["ok"], true);
    assert_eq!(cleared_body["semanticCache"]["items"], 0);
    assert_eq!(cleared_body["semanticCache"]["hits"], 0);

    let (invalid, invalid_body) = post_action(
        &app,
        Some(TEST_TOKEN),
        serde_json::json!({"action": "bogus"}),
    )
    .await;
    assert_eq!(invalid, StatusCode::BAD_REQUEST);
    assert_eq!(invalid_body["code"], "invalid_payload");
}

struct MockChatUpstream {
    address: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
    first_accepted: Arc<tokio::sync::Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockChatUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockChatUpstream {
    async fn start(answer: &'static str) -> Self {
        Self::start_with_behavior(answer, 0, 0).await
    }

    async fn start_with_behavior(answer: &'static str, fail_first: usize, hold_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let first_accepted = Arc::new(tokio::sync::Notify::new());
        let counter = requests.clone();
        let notify = first_accepted.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let counter = counter.clone();
                let notify = notify.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 8_192];
                    let mut header_end = None;
                    let mut expected_total = None;
                    loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head_text = String::from_utf8_lossy(&buf[..pos]);
                                let content_length = head_text
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        k.trim()
                                            .eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .unwrap_or(0);
                                expected_total = Some(pos + 4 + content_length);
                            }
                        }
                        if expected_total.is_some_and(|total| buf.len() >= total) {
                            break;
                        }
                    }
                    let split_at = header_end.unwrap_or(buf.len());
                    let body_text = String::from_utf8_lossy(&buf[split_at..]);
                    let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
                    let is_stream = parsed.get("stream") == Some(&Value::Bool(true));
                    let attempt_idx = counter.fetch_add(1, Ordering::SeqCst);
                    notify.notify_waiters();
                    if hold_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
                    }

                    let resp = if attempt_idx < fail_first {
                        let body =
                            json!({"error": {"message": "transient upstream 503"}}).to_string();
                        format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if is_stream {
                        let frame = json!({
                            "id": "chat-stream-1",
                            "model": "deepseek-chat",
                            "choices": [{"delta": {"content": answer}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9, "completion_tokens": 6}
                        })
                        .to_string();
                        let sse = format!("data: {frame}\n\ndata: [DONE]\n\n");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    } else {
                        let body = json!({
                            "id": "chat-json-1",
                            "model": "deepseek-chat",
                            "choices": [{"message": {"content": answer}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9, "completion_tokens": 6}
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            address,
            requests,
            first_accepted,
            handle,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/chat/completions", self.address)
    }
}

async fn post_chat(app: &axum::Router, payload: Value) -> (StatusCode, String) {
    let bytes = serde_json::to_vec(&payload).unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header("host", "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), 131_072).await.unwrap();
    (status, String::from_utf8_lossy(&raw).into_owned())
}

#[tokio::test]
async fn semantic_cache_and_trace_active_only_in_python_disabled_chat() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let upstream = MockChatUpstream::start("Native semantic cache answer text.").await;
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("DEEPSEEK_API_URL", upstream.url()),
        ("DEEPSEEK_API_KEY", "sk-cache-trace-test".to_string()),
        ("SEMANTIC_CACHE_ENABLED", "1".to_string()),
        ("SEMANTIC_CACHE_VERSION", "1".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "hash".to_string()),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", String::new()),
        ("TRACE_ENABLED", "1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", "shadow".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());

    // In shadow mode, Rust must not create or mutate .semantic-cache or .traces.
    let (shadow_status, shadow_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Hello cache"}],
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(shadow_status, StatusCode::OK);
    let shadow_json: Value = serde_json::from_str(&shadow_raw).unwrap();
    assert_eq!(shadow_json["content"], "Native semantic cache answer text.");
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 1);
    assert!(!root.path().join(".semantic-cache").exists());
    assert!(!root.path().join(".traces").exists());
    assert!(!root.path().join(".budget").exists());

    // In python_disabled mode, first chat populates semantic cache + trace store + budget ledger.
    unsafe { std::env::set_var("DEEPSEEK_RUNTIME_MODE", "python_disabled") };
    let (miss_status, miss_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Hello native semantic cache"}],
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(miss_status, StatusCode::OK);
    let miss_json: Value = serde_json::from_str(&miss_raw).unwrap();
    assert_eq!(miss_json["content"], "Native semantic cache answer text.");
    assert_eq!(miss_json["diagnostics"]["semanticCache"]["stored"], true);
    assert!(miss_json["diagnostics"]["costUsd"].is_f64());
    assert!(
        miss_json["diagnostics"]["traceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("trace_"))
    );
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 2);

    // Second identical request (non-stream) serves directly from cache without upstream call.
    let (hit_status, hit_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Hello native semantic cache"}],
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(hit_status, StatusCode::OK);
    let hit_json: Value = serde_json::from_str(&hit_raw).unwrap();
    assert_eq!(hit_json["content"], "Native semantic cache answer text.");
    assert_eq!(hit_json["diagnostics"]["semanticCache"]["hit"], true);
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 2);

    // Third identical request with stream=true also hits cache and emits NDJSON without upstream.
    let (stream_status, stream_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Hello native semantic cache"}],
            "toolsEnabled": false,
            "stream": true
        }),
    )
    .await;
    assert_eq!(stream_status, StatusCode::OK);
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 2);
    let events: Vec<Value> = stream_raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let done = events.last().expect("done event");
    assert_eq!(done["type"], "done");
    assert_eq!(done["content"], "Native semantic cache answer text.");
    assert_eq!(done["diagnostics"]["semanticCache"]["hit"], true);
    assert!(
        done["diagnostics"]["traceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("trace_"))
    );

    // Status reflects 1 item and 2 hits; clear resets counts back to 0.
    let (st_code, st_body) = call_status(&app, "GET", Some(TEST_TOKEN)).await;
    assert_eq!(st_code, StatusCode::OK);
    assert_eq!(st_body["semanticCache"]["items"], 1);
    assert_eq!(st_body["semanticCache"]["hits"], 2);
    assert!(root.path().join(".traces").join("traces.sqlite3").is_file());
    assert!(root.path().join(".budget").join("budget.db").is_file());

    let budget_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/budget")
                .header("host", "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(budget_resp.status(), StatusCode::OK);
    let budget_json: Value =
        serde_json::from_slice(&to_bytes(budget_resp.into_body(), 32_768).await.unwrap()).unwrap();
    assert_eq!(budget_json["budget"]["today"]["modelCalls"], 1);
    assert_eq!(budget_json["budget"]["today"]["totalTokens"], 15);

    let (clr_code, clr_body) =
        post_action(&app, Some(TEST_TOKEN), json!({"action": "clear"})).await;
    assert_eq!(clr_code, StatusCode::OK);
    assert_eq!(clr_body["semanticCache"]["items"], 0);
    assert_eq!(clr_body["semanticCache"]["hits"], 0);
}

async fn post_json(app: &axum::Router, uri: &str, payload: Value) -> (StatusCode, String) {
    let bytes = serde_json::to_vec(&payload).unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), 131_072).await.unwrap();
    (status, String::from_utf8_lossy(&raw).into_owned())
}

#[tokio::test]
async fn native_embeddings_reuse_paraphrases_within_one_context_and_model_revision() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let upstream = MockChatUpstream::start("Answer from the test chat provider.").await;
    let embeddings = Arc::new(AtomicUsize::new(0));
    let embed_app = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post({
            let embeddings = embeddings.clone();
            move |headers: axum::http::HeaderMap, axum::Json(input): axum::Json<Value>| {
                let embeddings = embeddings.clone();
                async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer embed-fixture");
                    assert_eq!(input["model"], "llama/embed-fixture");
                    assert_eq!(input["encoding_format"], "float");
                    let texts = input["input"].as_array().unwrap();
                    assert_eq!(texts.len(), 1);
                    assert!(matches!(
                        texts[0].as_str(),
                        Some("光纤怎样传输数据？" | "How does optical fiber carry data?")
                    ));
                    let mut vector = vec![0.0; 16];
                    vector[1] = 1.0;
                    embeddings.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "model": "llama/embed-fixture",
                        "data": [{"index": 0, "embedding": vector}],
                    }))
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let embed_origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, embed_app).await.unwrap() });

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("DEEPSEEK_API_URL", upstream.url()),
        ("DEEPSEEK_API_KEY", "sk-embedding-test".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("SEMANTIC_CACHE_ENABLED", "1".to_string()),
        ("SEMANTIC_CACHE_MIN_QUALITY", "0".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "llama_server".to_string()),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", "16".to_string()),
        (
            "LOCAL_RAG_EMBEDDING_MODEL",
            "llama/embed-fixture".to_string(),
        ),
        ("LOCAL_RAG_EMBEDDING_MODEL_SHA256", "a".repeat(64)),
        ("LOCAL_RAG_LLAMA_BASE_URL", embed_origin),
        ("LOCAL_RAG_LLAMA_TOKEN", "embed-fixture".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());
    let prompt = |text: &str, system: &str| {
        json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": text}],
            "systemPrompt": system,
            "memoryEnabled": false,
            "toolsEnabled": false,
            "stream": false,
        })
    };

    let cases = [
        (prompt("光纤怎样传输数据？", "Answer in Chinese."), 1, false),
        (
            prompt("How does optical fiber carry data?", "Answer in Chinese."),
            1,
            true,
        ),
        (
            prompt("How does optical fiber carry data?", "Answer in English."),
            2,
            false,
        ),
    ];
    for (request, chat_calls, hit) in cases {
        let (status, raw) = post_chat(&app, request).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        let answer: Value = serde_json::from_str(&raw).unwrap();
        let diagnostics = &answer["diagnostics"]["semanticCache"];
        assert_eq!(diagnostics["hit"] == true, hit, "{diagnostics}");
        assert_eq!(upstream.requests.load(Ordering::SeqCst), chat_calls);
    }
    assert_eq!(embeddings.load(Ordering::SeqCst), 3);

    let (status, raw) = post_chat(
        &app,
        prompt("What is the current time?", "Answer in Chinese."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    let answer: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        answer["diagnostics"]["semanticCache"]["skippedReason"],
        "fresh_query"
    );
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 3);
    assert_eq!(embeddings.load(Ordering::SeqCst), 3);

    let _next_model = EnvGuard::set(&[("LOCAL_RAG_EMBEDDING_MODEL_SHA256", "b".repeat(64))]);
    let (status, raw) = post_chat(
        &app,
        prompt("How does optical fiber carry data?", "Answer in Chinese."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 4);
    assert_eq!(embeddings.load(Ordering::SeqCst), 4);
}

async fn get_json(app: &axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", "127.0.0.1");
    if let Some(bearer) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), 65_536).await.unwrap();
    (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
}

#[tokio::test]
async fn openai_text_only_turns_share_cache_between_json_and_sse() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let upstream = MockChatUpstream::start("Shared OpenAI cache answer.").await;
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("DEEPSEEK_API_URL", upstream.url()),
        ("DEEPSEEK_API_KEY", "sk-cache-sdk-test".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("SEMANTIC_CACHE_ENABLED", "1".to_string()),
        ("SEMANTIC_CACHE_MIN_QUALITY", "0".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "hash".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());
    const ROUTE: &str = "/v1/chat/completions";
    for (index, initial_stream) in [true, false].into_iter().enumerate() {
        let _cache_version =
            EnvGuard::set(&[("SEMANTIC_CACHE_VERSION", format!("openai-test-{index}"))]);
        let mut prompt = json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": "Cache this answer."}],
            "tool_choice": "none",
            "stream": initial_stream,
        });
        let (status, raw) = post_json(&app, ROUTE, prompt.clone()).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert!(raw.contains("Shared OpenAI cache answer."));
        assert_eq!(upstream.requests.load(Ordering::SeqCst), index + 1);

        prompt["stream"] = json!(!initial_stream);
        let (status, raw) = post_json(&app, ROUTE, prompt).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert!(raw.contains("Shared OpenAI cache answer."));
        assert!(raw.contains("semantic-cache-"));
        if initial_stream {
            let answer: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(answer["usage"]["total_tokens"], 0);
        } else {
            assert!(raw.ends_with("data: [DONE]\n\n"));
        }
        assert_eq!(upstream.requests.load(Ordering::SeqCst), index + 1);
    }
}

#[tokio::test]
async fn python_disabled_budget_and_trace_cover_cascade_and_openai_routes() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let upstream = MockChatUpstream::start(
        "Cascade answer text long enough to clear the minimum cascade length threshold cleanly without escalation.",
    )
    .await;
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("DEEPSEEK_API_URL", upstream.url()),
        ("DEEPSEEK_API_KEY", "sk-cascade-openai-test".to_string()),
        ("SEMANTIC_CACHE_ENABLED", "0".to_string()),
        ("TRACE_ENABLED", "1".to_string()),
        ("MODEL_ROUTER_ENABLED", "1".to_string()),
        ("MODEL_ROUTER_CASCADE_ENABLED", "1".to_string()),
        ("MODEL_ROUTER_JUDGE_ENABLED", "0".to_string()),
        ("SCHEDULER_ENABLED", "1".to_string()),
        ("GATEWAY_REQUEST_QUEUE_ENABLED", "1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());

    // 1. Non-stream cascade /api/chat
    let (c1_status, c1_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Cascade JSON"}],
            "cascade": true,
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(c1_status, StatusCode::OK, "{c1_raw}");
    let c1_json: Value = serde_json::from_str(&c1_raw).unwrap();
    assert_eq!(c1_json["diagnostics"]["modelCascade"]["enabled"], true);
    assert!(c1_json["diagnostics"]["costUsd"].is_f64(), "{c1_json}");
    assert!(
        c1_json["diagnostics"]["traceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("trace_")),
        "{c1_json}"
    );

    // 2. Streaming cascade /api/chat
    let (c2_status, c2_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Cascade NDJSON"}],
            "cascade": true,
            "toolsEnabled": false,
            "stream": true
        }),
    )
    .await;
    assert_eq!(c2_status, StatusCode::OK, "{c2_raw}");
    let c2_events: Vec<Value> = c2_raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let c2_done = c2_events.last().expect("done event");
    assert_eq!(c2_done["type"], "done");
    assert!(c2_done["diagnostics"]["costUsd"].is_f64(), "{c2_done}");
    assert!(
        c2_done["diagnostics"]["traceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("trace_")),
        "{c2_done}"
    );

    // 3. Non-stream /v1/chat/completions
    let (o1_status, o1_raw) = post_json(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": "OpenAI JSON"}],
            "stream": false
        }),
    )
    .await;
    assert_eq!(o1_status, StatusCode::OK, "{o1_raw}");

    // 4. Streaming /v1/chat/completions
    let (o2_status, o2_raw) = post_json(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": "OpenAI SSE"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(o2_status, StatusCode::OK, "{o2_raw}");
    assert!(o2_raw.contains("data: [DONE]"), "{o2_raw}");

    let (b_status, b_json) = get_json(&app, "/api/budget", Some(TEST_TOKEN)).await;
    assert_eq!(b_status, StatusCode::OK);
    assert_eq!(b_json["budget"]["today"]["modelCalls"], 4);
    assert_eq!(b_json["budget"]["today"]["totalTokens"], 60);

    let trace_db = root.path().join(".traces").join("traces.sqlite3");
    let conn = Connection::open(trace_db).unwrap();
    let trace_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM trace_runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(trace_count, 4);

    let (rz_status, rz_json) = get_json(&app, "/readyz", None).await;
    assert_eq!(rz_status, StatusCode::OK);
    assert_eq!(rz_json["status"], "ready");
    assert_eq!(rz_json["checks"]["tracing"], "ok");

    let (gw_status, gw_json) = get_json(&app, "/api/gateway/status", Some(TEST_TOKEN)).await;
    assert_eq!(gw_status, StatusCode::OK);
    assert_eq!(gw_json["gateway"]["requestQueue"]["enabled"], true);
    assert!(gw_json["gateway"]["requestQueue"].get("ported").is_none());
    assert!(gw_json["gateway"]["scheduler"].get("ported").is_none());
    assert!(
        gw_json["gateway"]["scheduler"]["admitted"]
            .as_i64()
            .unwrap_or(0)
            >= 4
    );
}

#[tokio::test]
async fn python_disabled_retry_queue_dlq_and_backpressure_work_end_to_end() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();

    // 1. Flaky 503 twice then 200 OK recovers transparently via RequestQueue.
    let flaky = MockChatUpstream::start_with_behavior("Recovered after retries.", 2, 0).await;
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("DEEPSEEK_API_URL", flaky.url()),
        ("DEEPSEEK_API_KEY", "sk-resiliency-test".to_string()),
        ("SEMANTIC_CACHE_ENABLED", "0".to_string()),
        ("TRACE_ENABLED", "0".to_string()),
        ("SCHEDULER_ENABLED", "1".to_string()),
        ("SCHEDULER_MAX_CONCURRENCY", "2".to_string()),
        ("SCHEDULER_MAX_QUEUE_DEPTH", "4".to_string()),
        ("GATEWAY_REQUEST_QUEUE_ENABLED", "1".to_string()),
        ("GATEWAY_REQUEST_QUEUE_MAX_ATTEMPTS", "4".to_string()),
        (
            "GATEWAY_REQUEST_QUEUE_INITIAL_BACKOFF_SECONDS",
            "0.01".to_string(),
        ),
        (
            "GATEWAY_REQUEST_QUEUE_MAX_BACKOFF_SECONDS",
            "0.05".to_string(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
    ]);
    let app = build_app(root.path(), static_root.path());
    let (ok_status, ok_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Retry me"}],
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(ok_status, StatusCode::OK, "{ok_raw}");
    assert_eq!(flaky.requests.load(Ordering::SeqCst), 3);

    let queue_db = root.path().join(".request-queue").join("queue.sqlite3");
    let q_conn = Connection::open(&queue_db).unwrap();
    let (q_status, q_attempts): (String, i64) = q_conn
        .query_row(
            "SELECT status, attempt_count FROM request_queue_items ORDER BY created_at DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(q_status, "succeeded");
    assert_eq!(q_attempts, 3);

    let (gw_status, gw_json) = get_json(&app, "/api/gateway/status", Some(TEST_TOKEN)).await;
    assert_eq!(gw_status, StatusCode::OK);
    assert_eq!(gw_json["gateway"]["requestQueue"]["counts"]["succeeded"], 1);
    assert_eq!(gw_json["gateway"]["scheduler"]["admitted"], 1);

    // 2. Always-503 exhausts attempts and lands in DLQ.
    let dead = MockChatUpstream::start_with_behavior("unreachable", usize::MAX, 0).await;
    let _dead_env = EnvGuard::set(&[
        ("DEEPSEEK_API_URL", dead.url()),
        ("GATEWAY_REQUEST_QUEUE_MAX_ATTEMPTS", "2".to_string()),
        (
            "GATEWAY_REQUEST_QUEUE_INITIAL_BACKOFF_SECONDS",
            "0.005".to_string(),
        ),
    ]);
    let (fail_status, _fail_raw) = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "Exhaust retries"}],
            "toolsEnabled": false,
            "stream": false
        }),
    )
    .await;
    assert_eq!(fail_status, StatusCode::BAD_GATEWAY);
    let (sched_status, sched_json) = get_json(&app, "/api/scheduler", Some(TEST_TOKEN)).await;
    assert_eq!(sched_status, StatusCode::OK);
    assert_eq!(sched_json["scheduler"]["deadLetterQueue"]["count"], 1);
    assert_eq!(sched_json["deadLetters"][0]["reason"], "HTTP 503");
    assert_eq!(sched_json["deadLetters"][0]["attempts"], 2);

    // 3. Backpressure sheds excess concurrent request with 503 rate_limited and DLQ entry.
    let slow = MockChatUpstream::start_with_behavior("slow ok", 0, 200).await;
    let _bp_env = EnvGuard::set(&[
        ("DEEPSEEK_API_URL", slow.url()),
        ("SCHEDULER_MAX_CONCURRENCY", "1".to_string()),
        ("SCHEDULER_MAX_QUEUE_DEPTH", "1".to_string()),
        ("GATEWAY_REQUEST_QUEUE_ENABLED", "0".to_string()),
    ]);
    let first_req = post_chat(
        &app,
        json!({
            "messages": [{"role": "user", "content": "hold slot"}],
            "toolsEnabled": false,
            "stream": false
        }),
    );
    let second_req = async {
        slow.first_accepted.notified().await;
        post_chat(
            &app,
            json!({
                "messages": [{"role": "user", "content": "should shed"}],
                "toolsEnabled": false,
                "stream": false
            }),
        )
        .await
    };
    let ((s1, r1), (s2, r2)) = tokio::join!(first_req, second_req);
    assert_eq!(s1, StatusCode::OK, "{r1}");
    assert_eq!(s2, StatusCode::SERVICE_UNAVAILABLE, "{r2}");
    let shed_json: Value = serde_json::from_str(&r2).unwrap();
    assert_eq!(shed_json["code"], "rate_limited");

    let (final_status, final_sched) = get_json(&app, "/api/scheduler", Some(TEST_TOKEN)).await;
    assert_eq!(final_status, StatusCode::OK);
    assert!(final_sched["scheduler"]["shed"].as_i64().unwrap_or(0) >= 1);
    assert_eq!(
        final_sched["scheduler"]["deadLetterQueue"]["byReason"]["backpressure_shed"],
        1
    );
}

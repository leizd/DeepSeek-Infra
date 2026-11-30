//! Integration tests for `/share-target`, `GET /api/share-target`, and `POST /api/compress-context`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

const TEST_TOKEN: &str = "share-compress-test-token";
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

struct ScriptedUpstream {
    address: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
    received: Arc<std::sync::Mutex<Vec<Value>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ScriptedUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl ScriptedUpstream {
    async fn start(answer: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let counter = requests.clone();
        let recorder = received.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let counter = counter.clone();
                let recorder = recorder.clone();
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
                    let head = String::from_utf8_lossy(&buf[..split_at]).to_string();
                    let body = String::from_utf8_lossy(&buf[split_at..]).to_string();
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let auth_header = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("authorization")
                                .then(|| v.trim().to_string())
                        })
                        .unwrap_or_default();
                    counter.fetch_add(1, Ordering::SeqCst);
                    recorder
                        .lock()
                        .unwrap()
                        .push(json!({"auth": auth_header, "body": parsed}));
                    let resp_body = json!({
                        "choices": [{"message": {"content": answer}}],
                        "usage": {"prompt_tokens": 11, "completion_tokens": 7}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            address,
            requests,
            received,
            handle,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/chat/completions", self.address)
    }
}

fn build_app(static_root: &std::path::Path) -> axum::Router {
    let ui = static_root.join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "<main>ui</main>").unwrap();
    create_production_app(static_root).unwrap()
}

#[tokio::test]
async fn share_target_post_and_get_roundtrip_and_reject_disallowed_host() {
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
        ("OCR_ENABLED", "0".to_string()),
    ]);
    let app = build_app(static_root.path());

    let boundary = "----shareboundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nShared Doc\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"url\"\r\n\r\nhttps://example.com\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nhello share\r\n\
         --{boundary}--\r\n"
    );

    // Host allowlist is enforced on POST /share-target.
    let bad_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/share-target")
                .header(header::HOST, "evil.example")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::CONTENT_LENGTH, body.len().to_string())
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    let post_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/share-target")
                .header(header::HOST, "127.0.0.1")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::CONTENT_LENGTH, body.len().to_string())
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_resp.status(), StatusCode::SEE_OTHER);
    let location = post_resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let share_id = location.strip_prefix("/?share=").expect("redirect query");
    assert!(!share_id.is_empty());

    let unauth_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/share-target?id={share_id}"))
                .header(header::HOST, "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_get.status(), StatusCode::UNAUTHORIZED);

    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/share-target?id={share_id}"))
                .header(header::HOST, "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let raw = to_bytes(get_resp.into_body(), 65_536).await.unwrap();
    let payload: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(payload["ok"], true);
    let prompt = payload["share"]["prompt"].as_str().unwrap_or("");
    assert!(prompt.contains("Shared Doc"));
    assert!(prompt.contains("https://example.com"));
    assert_eq!(payload["share"]["attachments"][0]["name"], "note.txt");

    // Second fetch pops empty -> 404.
    let popped_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/share-target?id={share_id}"))
                .header(header::HOST, "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(popped_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn compress_context_route_serializes_and_calls_upstream() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    let upstream = ScriptedUpstream::start("## 用户偏好\n简洁中文").await;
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
        ("DEEPSEEK_API_KEY", "sk-compress-test".to_string()),
    ]);
    let app = build_app(static_root.path());

    let payload_bytes = serde_json::to_vec(&json!({
        "messages": [
            {"role": "user", "content": "请帮我重构 Rust 网关"},
            {"role": "assistant", "content": "好的，先补齐缺失路由。"},
        ],
        "previousSummary": "已有决策：禁止 cgo",
        "contextPins": ["保持 one_table_one_authoritative_writer"],
    }))
    .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/compress-context")
                .header(header::HOST, "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, payload_bytes.len().to_string())
                .body(Body::from(payload_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 32_768).await.unwrap()).unwrap();
    assert_eq!(body["compressedMessageCount"], 2);
    assert_eq!(body["summary"], "## 用户偏好\n简洁中文");
    assert_eq!(body["usage"]["prompt_tokens"], 11);
    assert_eq!(upstream.requests.load(Ordering::SeqCst), 1);

    let sent = upstream.received.lock().unwrap()[0].clone();
    assert_eq!(sent["auth"], "Bearer sk-compress-test");
    assert_eq!(sent["body"]["model"], "deepseek-v4-flash");
    assert_eq!(sent["body"]["temperature"], 0.2);
    let prompt_text = sent["body"]["messages"][1]["content"]
        .as_str()
        .unwrap_or("");
    assert!(prompt_text.contains("[1] 用户：\n请帮我重构 Rust 网关"));
    assert!(prompt_text.contains("[2] 助手：\n好的，先补齐缺失路由。"));
}

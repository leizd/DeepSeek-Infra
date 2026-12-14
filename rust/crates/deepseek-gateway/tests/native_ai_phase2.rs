//! End-to-end integration tests for multi-provider tool calling, multimodal
//! inputs, structured outputs, ordered pre-stream failover, `/v1/responses`,
//! `/v1/embeddings`, `/v1/rerank`, `/api/providers/status`, multi-provider
//! Workbench `/api/chat`, and multi-model local GGUF (`EDGE_LOCAL_MODELS`).

use std::fmt::Write as _;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, Uri, header},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "phase2-native-ai-token";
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
    _root: tempfile::TempDir,
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        let root = tempfile::tempdir().expect("temp workspace");
        let mut all: Vec<(&'static str, String)> = vec![(
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        )];
        for (k, v) in pairs {
            all.push((*k, (*v).to_string()));
        }
        let saved = all
            .iter()
            .map(|(name, value)| {
                let prev = std::env::var(name).ok();
                unsafe { std::env::set_var(name, value) };
                (*name, prev)
            })
            .collect();
        Self { _root: root, saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in self.saved.iter().rev() {
            match value {
                Some(v) => unsafe { std::env::set_var(name, v) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

fn sse_payload(events: &[Value]) -> String {
    let mut out = String::new();
    for event in events {
        let _ = write!(out, "data: {event}\n\n");
    }
    out
}

async fn start_server(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve stub");
    });
    format!("http://{addr}")
}

async fn send_json(
    app: &Router,
    method: &str,
    path: &str,
    payload: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let raw = payload.map(|v| v.to_string()).unwrap_or_default();
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
    if !raw.is_empty() {
        builder = builder
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, raw.len().to_string());
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(raw)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

#[tokio::test]
async fn multi_provider_tools_multimodal_structured_output_failover_and_workbench() {
    let _lock = EnvLock::acquire();
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let stub = Router::new().fallback({
        let calls = calls.clone();
        move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let calls = calls.clone();
            async move {
                let path = uri.path().to_string();
                calls.lock().unwrap().push((path.clone(), body.clone()));
                match path.as_str() {
                    "/v1/responses" => {
                        assert_eq!(headers[header::AUTHORIZATION], "Bearer p2-openai");
                        if body["model"] == "p2-flaky" {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        if body["stream"] == true {
                            let events = [
                                json!({"type": "response.reasoning_summary_text.delta", "delta": "checking "}),
                                json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_oai_1", "name": "get_weather"}}),
                                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"city\":\"Paris\"}"}),
                                json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 12, "output_tokens": 6}}}),
                            ];
                            return (
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                sse_payload(&events),
                            )
                                .into_response();
                        }
                        if body["tools"].is_array() {
                            assert_eq!(body["tools"][0]["name"], "get_weather");
                            assert_eq!(body["text"]["format"]["type"], "json_schema");
                            return Json(json!({
                                "status": "completed",
                                "output": [
                                    {"type": "reasoning", "summary": [{"text": "plan"}]},
                                    {"type": "function_call", "call_id": "call_oai_json", "name": "get_weather", "arguments": "{\"city\":\"Tokyo\"}"}
                                ],
                                "usage": {"input_tokens": 14, "output_tokens": 7}
                            }))
                            .into_response();
                        }
                        // Workbench multimodal call
                        let last_input = body["input"].as_array().unwrap().last().unwrap();
                        assert_eq!(last_input["content"][1]["type"], "input_image");
                        Json(json!({
                            "status": "completed",
                            "output": [
                                {"type": "reasoning", "summary": [{"text": "saw image"}]},
                                {"type": "message", "content": [{"type": "output_text", "text": "A tiny PNG pixel."}]}
                            ],
                            "usage": {"input_tokens": 9, "output_tokens": 4}
                        }))
                        .into_response()
                    }
                    "/v1/messages" => {
                        assert_eq!(headers["x-api-key"], "p2-anthropic");
                        if body["stream"] == true {
                            let events = [
                                json!({"type": "message_start", "message": {"usage": {"input_tokens": 6}}}),
                                json!({"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "step "}}),
                                json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Failover ok"}}),
                                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
                                json!({"type": "message_stop"}),
                            ];
                            return (
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                sse_payload(&events),
                            )
                                .into_response();
                        }
                        Json(json!({
                            "content": [
                                {"type": "thinking", "thinking": "backup path"},
                                {"type": "text", "text": "Recovered by Anthropic"}
                            ],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 7, "output_tokens": 5}
                        }))
                        .into_response()
                    }
                    "/v1beta/models/p2-gemini:generateContent" => {
                        assert_eq!(headers["x-goog-api-key"], "p2-gemini");
                        assert_eq!(
                            body["tools"][0]["functionDeclarations"][0]["name"],
                            "get_weather"
                        );
                        assert_eq!(
                            body["generationConfig"]["responseMimeType"],
                            "application/json"
                        );
                        assert_eq!(
                            body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
                            "image/png"
                        );
                        Json(json!({
                            "candidates": [{
                                "content": {"parts": [
                                    {"thought": true, "text": "gemini-think"},
                                    {"functionCall": {"name": "get_weather", "args": {"city": "Rome"}}}
                                ]},
                                "finishReason": "STOP"
                            }],
                            "usageMetadata": {"promptTokenCount": 8, "candidatesTokenCount": 3, "thoughtsTokenCount": 2}
                        }))
                        .into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }
    });
    let origin = start_server(stub).await;
    let _env = EnvGuard::set(&[
        ("AUTH_DISABLED", "0"),
        ("AUTH_TOKEN", TEST_TOKEN),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled"),
        ("EDGE_INFERENCE_ENABLED", "0"),
        ("DEEPSEEK_PROVIDER_AUTO_ENABLED", "1"),
        ("DEEPSEEK_PROVIDER_CIRCUIT_FAILURES", "2"),
        (
            "DEEPSEEK_PROVIDER_MODELS",
            "openai/p2-flaky,anthropic/p2-backup,openai/p2-tools,gemini/p2-gemini",
        ),
        (
            "DEEPSEEK_PROVIDER_PRICES",
            r#"{"openai/p2-flaky":{"input":1,"output":1},"anthropic/p2-backup":{"input":2,"output":2},"openai/p2-tools":{"input":5,"output":10},"gemini/p2-gemini":{"input":4,"output":8}}"#,
        ),
        ("DEEPSEEK_OPENAI_ORIGIN", &origin),
        ("DEEPSEEK_ANTHROPIC_ORIGIN", &origin),
        ("DEEPSEEK_GEMINI_ORIGIN", &origin),
        ("OPENAI_API_KEY", "p2-openai"),
        ("ANTHROPIC_API_KEY", "p2-anthropic"),
        ("GEMINI_API_KEY", "p2-gemini"),
    ]);
    let app = deepseek_gateway::create_app();

    // 1. Tool calling + multimodal + JSON Schema on OpenAI Responses (JSON & SSE) and Gemini
    let rich_request = |model: &str, stream: bool| {
        json!({
            "model": model,
            "stream": stream,
            "stream_options": {"include_usage": true},
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "Check weather for this city."},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
                ]
            }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }
            }],
            "tool_choice": "auto",
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "weather_out",
                    "schema": {"type": "object", "properties": {"city": {"type": "string"}}}
                }
            },
            "stop": ["DONE"]
        })
    };

    let (status, headers, bytes) = send_json(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(rich_request("openai/p2-tools", false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-deepseek-provider-used"], "openai/p2-tools");
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(body["choices"][0]["message"]["reasoning_content"], "plan");
    assert_eq!(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );

    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(rich_request("openai/p2-tools", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sse = std::str::from_utf8(&bytes).unwrap();
    assert!(sse.contains("\"reasoning_content\":\"checking \""));
    assert!(sse.contains("\"name\":\"get_weather\""));
    assert!(sse.contains("\"finish_reason\":\"tool_calls\""));
    assert!(sse.ends_with("data: [DONE]\n\n"));

    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(rich_request("gemini/p2-gemini", false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let gem: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(gem["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        gem["choices"][0]["message"]["reasoning_content"],
        "gemini-think"
    );
    assert_eq!(
        gem["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );

    // 2. Ordered pre-stream failover via `route/auto` (cheapest openai/p2-flaky returns 503 -> fails over to anthropic/p2-backup)
    let (status, headers, bytes) = send_json(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({
            "model": "route/auto",
            "stream": false,
            "messages": [{"role": "user", "content": "Analyze this complex distributed architecture design tradeoff in detail."}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-deepseek-provider-used"], "anthropic/p2-backup");
    assert_eq!(headers["x-deepseek-failover-count"], "1");
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "Recovered by Anthropic"
    );

    // 3. Explicit `fallbackModels` failover (streaming)
    let (status, headers, bytes) = send_json(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({
            "model": "openai/p2-flaky",
            "fallbackModels": ["anthropic/p2-backup"],
            "stream": true,
            "messages": [{"role": "user", "content": "Hello failover"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-deepseek-provider-used"], "anthropic/p2-backup");
    assert_eq!(headers["x-deepseek-failover-count"], "1");
    let sse = std::str::from_utf8(&bytes).unwrap();
    assert!(sse.contains("Failover ok"));

    // 4. `GET /api/providers/status` reflects tripped circuit on `openai/p2-flaky` and live latency on `anthropic/p2-backup`
    let (status, _, bytes) = send_json(&app, "GET", "/api/providers/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let status_doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status_doc["ok"], true);
    assert_eq!(status_doc["providers"]["autoEnabled"], true);
    let models = status_doc["providers"]["models"].as_array().unwrap();
    let flaky = models
        .iter()
        .find(|m| m["id"] == "openai/p2-flaky")
        .unwrap();
    assert_eq!(flaky["circuit"], "open");
    let backup = models
        .iter()
        .find(|m| m["id"] == "anthropic/p2-backup")
        .unwrap();
    assert_eq!(backup["circuit"], "closed");
    assert!(backup["latencyMs"].is_number());

    // 5. Workbench `/api/chat` with external multi-provider model + image attachment conversion + privacy enforcement
    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/api/chat",
        Some(json!({
            "model": "openai/p2-tools",
            "stream": false,
            "messages": [{
                "role": "user",
                "content": "What is in this attachment?",
                "attachments": [{"name": "dot.png", "imageData": "data:image/png;base64,iVBORw0KGgo="}]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let wb: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wb["content"], "A tiny PNG pixel.");
    assert_eq!(wb["reasoning"], "saw image");
    assert_eq!(wb["diagnostics"]["provider"], "openai");

    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/api/chat",
        Some(json!({
            "model": "openai/p2-tools",
            "privacy": "local_only",
            "stream": false,
            "messages": [{"role": "user", "content": "Private prompt"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let denied: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denied["code"], "PRIVACY_REQUIRES_LOCAL_MODEL");
    // 3 rich calls + 2 route/auto (fail+backup) + 2 fallbackModels (fail+backup) + 1 workbench multimodal
    assert_eq!(calls.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn inbound_responses_embeddings_rerank_and_multi_local_models() {
    let _lock = EnvLock::acquire();
    let embed_batches = Arc::new(AtomicUsize::new(0));
    let stub = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [
                        {"id": "llama/primary-chat"},
                        {"id": "llama/coder-local"}
                    ]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let model = body["model"].as_str().unwrap_or("llama/primary-chat");
                let has_tools = body["tools"].is_array();
                if body["stream"] == true {
                    let frames = [
                        json!({"id": "cmpl_local", "model": model, "choices": [{"delta": {"content": "Local streamed"}, "finish_reason": null}]}),
                        json!({"id": "cmpl_local", "model": model, "choices": [{"delta": {}, "finish_reason": "stop"}]}),
                        json!({"id": "cmpl_local", "model": model, "choices": [], "usage": {"prompt_tokens": 6, "completion_tokens": 3, "total_tokens": 9}}),
                    ];
                    let mut text = sse_payload(&frames);
                    text.push_str("data: [DONE]\n\n");
                    return ([(header::CONTENT_TYPE, "text/event-stream")], text).into_response();
                }
                if has_tools {
                    assert_eq!(body["tools"][0]["type"], "function");
                    assert_eq!(body["tools"][0]["function"]["name"], "run_check");
                    assert_eq!(body["response_format"]["type"], "json_schema");
                    return Json(json!({
                        "id": "cmpl_tool",
                        "model": model,
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_local_1",
                                    "type": "function",
                                    "function": {"name": "run_check", "arguments": "{\"target\":\"rust\"}"}
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 11, "completion_tokens": 5, "total_tokens": 16}
                    }))
                    .into_response();
                }
                Json(json!({
                    "id": "cmpl_ok",
                    "model": model,
                    "choices": [{"message": {"role": "assistant", "content": format!("Reply from {model}")}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 4, "total_tokens": 9}
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/responses",
            post(|Json(body): Json<Value>| async move {
                if body["stream"] == true {
                    let events = [
                        json!({"type": "response.output_text.delta", "delta": "Fast "}),
                        json!({"type": "response.output_text.delta", "delta": "path"}),
                        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 4, "output_tokens": 2}}}),
                    ];
                    return (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse_payload(&events),
                    )
                        .into_response();
                }
                Json(json!({
                    "status": "completed",
                    "output": [
                        {"type": "message", "content": [{"type": "output_text", "text": "Responses JSON ok"}]}
                    ],
                    "usage": {"input_tokens": 6, "output_tokens": 3}
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/embeddings",
            post({
                let embed_batches = embed_batches.clone();
                move |Json(body): Json<Value>| {
                    let embed_batches = embed_batches.clone();
                    async move {
                        embed_batches.fetch_add(1, Ordering::Relaxed);
                        let inputs = body["input"].as_array().unwrap();
                        let data: Vec<Value> = inputs
                            .iter()
                            .enumerate()
                            .map(|(i, _)| {
                                let mut vec = vec![0.0_f64; 16];
                                vec[0] = 1.0;
                                vec[1] = (i as f64) * 0.01;
                                json!({"index": i, "embedding": vec})
                            })
                            .collect();
                        Json(json!({"model": "llama/p2-embed", "data": data}))
                    }
                }
            }),
        )
        .route(
            "/v1/rerank",
            post(|Json(body): Json<Value>| async move {
                let docs = body["documents"].as_array().unwrap();
                let results: Vec<Value> = docs
                    .iter()
                    .enumerate()
                    .map(|(idx, doc)| {
                        let score = if doc.as_str().unwrap().contains("Rust") {
                            0.95
                        } else {
                            0.12
                        };
                        json!({"index": idx, "relevance_score": score})
                    })
                    .collect();
                Json(json!({"model": "llama/p2-rerank", "results": results}))
            }),
        );

    let origin = start_server(stub).await;
    let extra_local = json!([{
        "alias": "llama/coder-local",
        "baseUrl": origin,
        "contextTokens": 8192
    }])
    .to_string();
    let digest = "c".repeat(64);
    let _env = EnvGuard::set(&[
        ("AUTH_DISABLED", "0"),
        ("AUTH_TOKEN", TEST_TOKEN),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled"),
        ("EDGE_INFERENCE_ENABLED", "1"),
        ("EDGE_INFERENCE_PROVIDER", "llama_server"),
        ("EDGE_MODEL_NAME", "llama/primary-chat"),
        ("EDGE_LLAMA_BASE_URL", &origin),
        ("EDGE_LOCAL_MODELS", &extra_local),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "llama_server"),
        ("LOCAL_RAG_EMBEDDING_MODEL", "llama/p2-embed"),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", "16"),
        ("LOCAL_RAG_EMBEDDING_MODEL_SHA256", &digest),
        ("LOCAL_RAG_LLAMA_BASE_URL", &origin),
        ("LOCAL_RAG_RERANKER_BASE_URL", &origin),
        ("LOCAL_RAG_RERANKER_MODEL", "llama/p2-rerank"),
        ("DEEPSEEK_PROVIDER_MODELS", "openai/p2-resp"),
        ("DEEPSEEK_OPENAI_ORIGIN", &origin),
        ("OPENAI_API_KEY", "p2-openai-resp"),
    ]);
    let app = deepseek_gateway::create_app();

    // 1. Multi-model local discovery preserves primary at `/models/2` and first `llama/*` in `/v1/models`
    let (status, _, bytes) = send_json(&app, "GET", "/api/config", None).await;
    assert_eq!(status, StatusCode::OK);
    let cfg: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(cfg["models"][2], "llama/primary-chat");
    assert_eq!(cfg["models"][3], "llama/coder-local");
    assert!(
        cfg["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "openai/p2-resp")
    );

    let (status, _, bytes) = send_json(&app, "GET", "/v1/models", None).await;
    assert_eq!(status, StatusCode::OK);
    let catalog: Value = serde_json::from_slice(&bytes).unwrap();
    let local_ids: Vec<&str> = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| id.starts_with("llama/"))
        .collect();
    assert_eq!(local_ids, vec!["llama/primary-chat", "llama/coder-local"]);

    // 2. Inbound `/v1/responses`: direct provider JSON + SSE, and unified delegation to secondary `llama/coder-local` with tools & schema
    let (status, headers, bytes) = send_json(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({
            "model": "openai/p2-resp",
            "instructions": "Be brief.",
            "input": "Hello Responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-deepseek-provider-used"], "openai/p2-resp");
    let resp_doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(resp_doc["object"], "response");
    assert_eq!(resp_doc["status"], "completed");
    assert_eq!(resp_doc["output_text"], "Responses JSON ok");
    assert_eq!(resp_doc["usage"]["total_tokens"], 9);

    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({
            "model": "openai/p2-resp",
            "stream": true,
            "input": "Stream Responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sse = std::str::from_utf8(&bytes).unwrap();
    assert!(sse.contains("event: response.created"));
    assert!(sse.contains("event: response.output_text.delta"));
    assert!(sse.contains("event: response.completed"));
    assert!(sse.contains("Fast path"));

    // Secondary local GGUF model via `/v1/responses` with flat Responses tools + json_schema
    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({
            "model": "llama/coder-local",
            "input": "Check the rust crate",
            "tools": [{"type": "function", "name": "run_check", "parameters": {"type": "object"}}],
            "text": {"format": {"type": "json_schema", "name": "check_out", "schema": {"type": "object"}}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let local_resp: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(local_resp["model"], "llama/coder-local");
    assert_eq!(local_resp["output"][0]["type"], "function_call");
    assert_eq!(local_resp["output"][0]["name"], "run_check");

    // Local GGUF streaming via `/v1/responses`
    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({
            "model": "llama/coder-local",
            "stream": true,
            "input": "Say hi"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let local_sse = std::str::from_utf8(&bytes).unwrap();
    assert!(local_sse.contains("Local streamed"));
    assert!(local_sse.contains("event: response.completed"));

    // 3. Inbound `/v1/embeddings`: batch > 16 chunking (18 items -> 2 batches) + base64 encoding + 404 unknown model
    let before_batches = embed_batches.load(Ordering::Relaxed);
    let eighteen: Vec<String> = (0..18).map(|i| format!("chunk {i}")).collect();
    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/embeddings",
        Some(json!({"model": "llama/p2-embed", "input": eighteen})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let emb: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(emb["object"], "list");
    assert_eq!(emb["data"].as_array().unwrap().len(), 18);
    assert_eq!(embed_batches.load(Ordering::Relaxed) - before_batches, 2);

    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/embeddings",
        Some(json!({"input": "base64 vector", "encoding_format": "base64"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let b64_doc: Value = serde_json::from_slice(&bytes).unwrap();
    let raw_vec = STANDARD
        .decode(b64_doc["data"][0]["embedding"].as_str().unwrap())
        .unwrap();
    assert_eq!(raw_vec.len(), 16 * 4);

    let (status, _, _) = send_json(
        &app,
        "POST",
        "/v1/embeddings",
        Some(json!({"model": "llama/missing", "input": "hello"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 4. Inbound `/v1/rerank`: top_n + return_documents + 404 unknown model
    let (status, _, bytes) = send_json(
        &app,
        "POST",
        "/v1/rerank",
        Some(json!({
            "model": "llama/p2-rerank",
            "query": "Rust gateway",
            "documents": ["Unrelated recipe", "Rust native gateway architecture", "Another unrelated note"],
            "top_n": 2,
            "return_documents": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rerank: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(rerank["model"], "llama/p2-rerank");
    assert_eq!(rerank["results"].as_array().unwrap().len(), 2);
    assert_eq!(rerank["results"][0]["index"], 1);
    assert_eq!(
        rerank["results"][0]["document"]["text"],
        "Rust native gateway architecture"
    );

    let (status, _, _) = send_json(
        &app,
        "POST",
        "/v1/rerank",
        Some(json!({"model": "llama/wrong", "query": "q", "documents": ["a"]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

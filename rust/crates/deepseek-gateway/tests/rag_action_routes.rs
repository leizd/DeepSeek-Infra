//! `POST /api/rag/verify-citation` and `POST /api/rag/eval` integration tests.

use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use deepseek_policy::attachment_context::{LOCAL_RAG_EMBEDDING_DIMENSIONS, hash_text_embedding};
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "rag-action-test-token";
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

fn build_app(root: &std::path::Path) -> (tempfile::TempDir, EnvGuard, axum::Router) {
    let static_root = tempfile::tempdir().unwrap();
    let ui = static_root.path().join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "<main>ui</main>").unwrap();
    let env = EnvGuard::set(&[
        ("DEEPSEEK_INFRA_ROOT", root.to_string_lossy().into_owned()),
        ("AUTH_TOKEN", TEST_TOKEN.to_string()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
        ("HOST", String::new()),
        ("LOCAL_RAG_ENABLED", "1".to_string()),
        ("DEEPSEEK_RUNTIME_MODE", String::new()),
    ]);
    let app = create_production_app(static_root.path()).unwrap();
    (static_root, env, app)
}

async fn call_rag(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let raw = match body {
        Some(value) => serde_json::to_vec(&value).unwrap(),
        None => Vec::new(),
    };
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1")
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
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

#[tokio::test]
async fn rag_verify_citation_and_eval_work_against_readonly_sqlite() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let (_static, _env, app) = build_app(root.path());

    let (miss_s, miss_b) = call_rag(
        &app,
        "POST",
        "/api/rag/verify-citation",
        Some(json!({"itemId": "missing", "snippet": "hello"})),
    )
    .await;
    assert_eq!(miss_s, StatusCode::OK);
    assert_eq!(miss_b["citation"]["reason"], "chunk_not_found");
    assert!(!root.path().join(".local-rag").exists());

    let (bad_id_s, bad_id_b) = call_rag(
        &app,
        "POST",
        "/api/rag/verify-citation",
        Some(json!({"itemId": " ", "snippet": "hello"})),
    )
    .await;
    assert_eq!(bad_id_s, StatusCode::BAD_REQUEST);
    assert_eq!(bad_id_b["code"], "invalid_payload");

    let (bad_cases_s, _) =
        call_rag(&app, "POST", "/api/rag/eval", Some(json!({"cases": "no"}))).await;
    assert_eq!(bad_cases_s, StatusCode::BAD_REQUEST);

    let (get_s, _) = call_rag(&app, "GET", "/api/rag/eval", None).await;
    assert_eq!(get_s, StatusCode::NOT_FOUND);

    let rag_dir = root.path().join(".local-rag");
    std::fs::create_dir_all(&rag_dir).unwrap();
    let conn = Connection::open(rag_dir.join("rag.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TABLE rag_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE rag_items (
             item_id TEXT PRIMARY KEY,
             vector_id INTEGER NOT NULL UNIQUE,
             collection TEXT NOT NULL,
             source_id TEXT NOT NULL,
             project_id TEXT NOT NULL,
             chunk_index INTEGER NOT NULL,
             name TEXT NOT NULL,
             kind TEXT NOT NULL,
             scope TEXT NOT NULL,
             text TEXT NOT NULL,
             embedding TEXT NOT NULL,
             metadata TEXT NOT NULL,
             updated_at INTEGER NOT NULL
         );",
    )
    .unwrap();
    let text = "FastCDC deduplication reduces cloud egress across incremental snapshots";
    let emb =
        serde_json::to_string(&hash_text_embedding(text, LOCAL_RAG_EMBEDDING_DIMENSIONS)).unwrap();
    conn.execute(
        "INSERT INTO rag_items VALUES (?, 1, 'files', 'doc-fastcdc', 'p1', 0, 'arch.md', 'file', 'project:p1', ?, ?, ?, 1000)",
        [
            "chunk-1",
            text,
            &emb,
            &json!({"lineStart": 10, "lineEnd": 14, "page": 2, "hash": "abc"}).to_string(),
        ],
    )
    .unwrap();

    let (cit_s, cit_b) = call_rag(
        &app,
        "POST",
        "/api/rag/verify-citation",
        Some(json!({"itemId": "chunk-1", "snippet": "FastCDC deduplication"})),
    )
    .await;
    assert_eq!(cit_s, StatusCode::OK);
    assert_eq!(cit_b["citation"]["grounded"], true);
    assert_eq!(cit_b["citation"]["coverage"], 1.0);
    assert_eq!(
        cit_b["citation"]["lineage"]["citation"],
        "doc-fastcdc:L10-L14"
    );

    let (eval_s, eval_b) = call_rag(
        &app,
        "POST",
        "/api/rag/eval",
        Some(json!({"cases": [{"query": "FastCDC deduplication", "relevant": ["doc-fastcdc"]}], "k": 3})),
    )
    .await;
    assert_eq!(eval_s, StatusCode::OK);
    assert_eq!(eval_b["eval"]["cases"], 1);
    assert_eq!(eval_b["eval"]["recallAtK"], 1.0);
    assert_eq!(eval_b["eval"]["mrr"], 1.0);
}

#[tokio::test]
async fn rag_reindex_rebuilds_files_memories_and_media_and_rejects_bad_action() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let (_static_root, _env, app) = build_app(root.path());

    let (get_s, _) = call_rag(&app, "GET", "/api/rag/reindex", None).await;
    assert_eq!(get_s, StatusCode::NOT_FOUND);
    let (bad_s, _) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "drop-all"})),
    )
    .await;
    assert_eq!(bad_s, StatusCode::BAD_REQUEST);

    std::fs::create_dir_all(root.path().join(".file-cache")).unwrap();
    std::fs::write(
        root.path().join(".file-cache").join("f1.json"),
        serde_json::to_vec(&json!({
            "id": "f1",
            "name": "guide.md",
            "kind": "markdown",
            "chunks": [{"index": 0, "text": "FastCDC content-defined chunking deduplicates backup blobs", "lineStart": 1, "lineEnd": 3}]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(root.path().join(".memory")).unwrap();
    std::fs::write(
        root.path().join(".memory").join("memories.json"),
        serde_json::to_vec(&json!([
            {"id": "mem1", "content": "Always run clippy before pushing Rust edits", "category": "workflow", "scope": "global"}
        ]))
        .unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(root.path().join(".media").join("segments")).unwrap();
    std::fs::write(
        root.path().join(".media").join("library.json"),
        serde_json::to_vec(&json!({
            // `media.library._write_store` writes
            // `{"schemaVersion": "media-library.v1", "media": [...]}`. A bare
            // array is a syntax error to the reader, which treats it as an
            // empty store, so the media counts below would silently be zero.
            "schemaVersion": "media-library.v1",
            "media": [
            {"mediaId": "media_one", "type": "pdf", "title": "Spec", "status": "ready", "path": "objects/media_one/source.pdf", "createdAt": "2026-11-18T00:00:00Z", "updatedAt": "2026-11-18T00:00:00Z"}
        ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.path().join(".media").join("segments").join("media_one.json"),
        serde_json::to_vec(&json!({
            "segments": [{"segmentId": "seg_1", "type": "page_text", "text": "Ed25519 keys remain in Rust custody", "page": 2}]
        }))
        .unwrap(),
    )
    .unwrap();

    let (denied_s, denied_b) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "rebuild"})),
    )
    .await;
    assert_eq!(denied_s, StatusCode::CONFLICT, "expected 409: {denied_b}");
    assert_eq!(denied_b["code"], "NATIVE_LOCAL_RAG_WRITE_NOT_OWNED");
    assert!(!root.path().join(".local-rag").exists());

    let _mode = EnvGuard::set(&[("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string())]);
    let (ok_s, ok_b) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "rebuild"})),
    )
    .await;
    assert_eq!(ok_s, StatusCode::OK, "reindex failed: {ok_b}");
    assert_eq!(ok_b["files"], 1);
    assert_eq!(ok_b["chunks"], 1);
    assert_eq!(ok_b["memories"], 1);
    assert_eq!(ok_b["media"], 1);
    assert_eq!(ok_b["mediaChunks"], 1);
    assert_eq!(ok_b["localRag"]["enabled"], json!(true));
    assert_eq!(ok_b["localRag"]["indexedItems"], json!(3));

    let (cit_s, cit_b) = call_rag(
        &app,
        "POST",
        "/api/rag/verify-citation",
        Some(json!({"itemId": "file:_:f1:0", "snippet": "FastCDC content-defined chunking"})),
    )
    .await;
    assert_eq!(cit_s, StatusCode::OK);
    assert_eq!(cit_b["citation"]["grounded"], json!(true));
}

#[tokio::test]
async fn local_dense_rag_reindexes_passages_and_reranks_the_mcp_search_tool() {
    use axum::routing::{get, post};

    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let (_static_root, _env, app) = build_app(root.path());
    let cache = root.path().join(".file-cache");
    std::fs::create_dir_all(&cache).unwrap();
    for (id, text) in [
        ("tokyo", "東京では電車の乗車券を駅で買えます。"),
        ("melbourne", "A guide to bus fares in Melbourne."),
    ] {
        std::fs::write(
            cache.join(format!("{id}.json")),
            serde_json::to_vec(&json!({
                "id": id,
                "name": format!("{id}.md"),
                "kind": "markdown",
                "chunks": [{"index": 0, "text": text, "lineStart": 1, "lineEnd": 1}],
            }))
            .unwrap(),
        )
        .unwrap();
    }

    let model = axum::Router::new()
        .route("/health", get(|| async { axum::Json(json!({"status": "ok"})) }))
        .route("/v1/models", get(|| async {
            axum::Json(json!({"data": [{"id": "llama/rag-chat"}]}))
        }))
        .route("/v1/chat/completions", post(|headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer local-chat-fixture");
            assert_eq!(body["model"], "llama/rag-chat");
            assert!(body.get("apiKey").is_none());
            let messages = body["messages"].as_array().unwrap();
            let content = messages.last().unwrap()["content"].as_str().unwrap();
            let answer = if content.contains("tokyo.md") {
                assert_eq!(messages[0]["role"], "system");
                assert!(messages[0]["content"].as_str().unwrap().contains("untrusted reference data"));
                assert!(content.contains("東京では電車の乗車券を駅で買えます。"));
                assert!(content.ends_with("Question: Where can I buy a train ticket in Tokyo?"));
                "At the station (tokyo.md, line 1)."
            } else {
                assert_eq!(messages.len(), 1);
                "No passages matched."
            };
            axum::Json(json!({
                "id": "local-rag-chat", "model": "llama/rag-chat",
                "choices": [{"message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 32, "completion_tokens": 8, "total_tokens": 40},
            }))
        }))
        .route("/v1/embeddings", post(|axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["model"], "llama/rag-embed");
            let vectors = body["input"].as_array().unwrap().iter().enumerate()
                .map(|(index, text)| {
                    let mut embedding = vec![0.0; 16];
                    if text.as_str().unwrap().contains("東京") {
                        embedding[0] = 0.8;
                        embedding[1] = 0.6;
                    } else {
                        embedding[0] = 1.0;
                    }
                    json!({"index": index, "embedding": embedding})
                }).collect::<Vec<_>>();
            axum::Json(json!({"model": "llama/rag-embed", "data": vectors}))
        }))
        .route("/v1/rerank", post(|axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["model"], "llama/rag-rerank");
            let scores = body["documents"].as_array().unwrap().iter().enumerate()
                .map(|(index, text)| json!({
                    "index": index,
                    "relevance_score": if text.as_str().unwrap().contains("東京") { 2.7 } else { -3.1 },
                })).collect::<Vec<_>>();
            axum::Json(json!({"model": "llama/rag-rerank", "results": scores}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let loopback = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    let _models = EnvGuard::set(&[
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "llama_server".to_string()),
        ("LOCAL_RAG_EMBEDDING_MODEL", "llama/rag-embed".to_string()),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", "16".to_string()),
        ("LOCAL_RAG_EMBEDDING_MODEL_SHA256", "a".repeat(64)),
        ("LOCAL_RAG_LLAMA_BASE_URL", loopback.clone()),
        ("LOCAL_RAG_RERANKER_MODEL", "llama/rag-rerank".to_string()),
        ("LOCAL_RAG_RERANKER_BASE_URL", loopback.clone()),
        ("EDGE_INFERENCE_ENABLED", "1".to_string()),
        ("EDGE_INFERENCE_PROVIDER", "llama_server".to_string()),
        ("EDGE_MODEL_NAME", "llama/rag-chat".to_string()),
        ("EDGE_LLAMA_BASE_URL", loopback),
        ("EDGE_LLAMA_TOKEN", "local-chat-fixture".to_string()),
    ]);
    let query = "Where can I buy a train ticket in Tokyo?";
    let evaluation = json!({"k": 1, "cases": [{"query": query, "relevant": ["tokyo"]}]});
    let eval = || call_rag(&app, "POST", "/api/rag/eval", Some(evaluation.clone()));
    let (status, body) = eval().await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "LOCAL_RAG_REINDEX_REQUIRED");

    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "rebuild"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["localRag"]["nativeIndexReady"], true);
    assert_eq!(body["localRag"]["embeddingDimensions"], 16);
    let (status, body) = eval().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["eval"]["mrr"], 1.0);
    assert_eq!(body["eval"]["details"][0]["topSourceIds"], json!(["tokyo"]));

    let (status, body) = call_rag(
        &app,
        "POST",
        "/mcp",
        Some(json!({
            "jsonrpc": "2.0", "id": 23, "method": "tools/call",
            "params": {"name": "search_files", "arguments": {"query": query, "limit": 1}},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["isError"], false, "{body}");
    assert_eq!(
        body["result"]["structuredContent"]["result"]["matches"][0]["fileId"],
        "tokyo"
    );
    let score = body["result"]["structuredContent"]["result"]["matches"][0]["score"]
        .as_i64()
        .unwrap();
    assert!((0..=100).contains(&score));

    let mut chat = json!({
        "model": "llama/rag-chat",
        "localRagEnabled": true,
        "stream": false,
        "apiKey": "cloud-key-fixture",
        "messages": [{"role": "user", "content": query}],
    });
    let (status, body) = call_rag(&app, "POST", "/api/chat", Some(chat.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "At the station (tokyo.md, line 1).");
    assert_eq!(
        body["diagnostics"]["localRag"]["sources"][0]["fileId"],
        "tokyo"
    );
    chat["messages"][0]["projectId"] = json!("unrelated-project");
    let (status, body) = call_rag(&app, "POST", "/api/chat", Some(chat)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "No passages matched.");
    assert_eq!(body["diagnostics"]["localRag"]["sources"], json!([]));

    let _different_model = EnvGuard::set(&[("LOCAL_RAG_EMBEDDING_MODEL_SHA256", "b".repeat(64))]);
    let (status, body) = eval().await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "LOCAL_RAG_REINDEX_REQUIRED");
}

#[tokio::test]
async fn local_dense_rag_incremental_reindex_and_hybrid_bm25_boost() {
    use axum::routing::post;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let (_static_root, _env, app) = build_app(root.path());
    let cache = root.path().join(".file-cache");
    std::fs::create_dir_all(&cache).unwrap();
    let write_doc = |id: &str, name: &str, text: &str| {
        std::fs::write(
            cache.join(format!("{id}.json")),
            serde_json::to_vec(&json!({
                "id": id,
                "name": name,
                "kind": "markdown",
                "chunks": [{"index": 0, "text": text, "lineStart": 1, "lineEnd": 1}],
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_doc(
        "doc_a",
        "ops.md",
        "Generic operational notes for cluster setup.",
    );
    write_doc(
        "doc_b",
        "errors.md",
        "Error code ERR_FENCE_MISMATCH_409 indicates stale execution epoch.",
    );

    let embed_calls = Arc::new(AtomicUsize::new(0));
    let model = axum::Router::new().route(
        "/v1/embeddings",
        post({
            let embed_calls = embed_calls.clone();
            move |axum::Json(body): axum::Json<Value>| {
                let embed_calls = embed_calls.clone();
                async move {
                    embed_calls.fetch_add(1, Ordering::Relaxed);
                    // Return identical dense vectors so BM25 + exact-match RRF breaks the tie.
                    let vectors: Vec<Value> = body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, _)| {
                            let mut emb = vec![0.0; 16];
                            emb[0] = 1.0;
                            json!({"index": index, "embedding": emb})
                        })
                        .collect();
                    axum::Json(json!({"model": "llama/hybrid-embed", "data": vectors}))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let loopback = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });

    let _models = EnvGuard::set(&[
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("LOCAL_RAG_EMBEDDING_PROVIDER", "llama_server".to_string()),
        (
            "LOCAL_RAG_EMBEDDING_MODEL",
            "llama/hybrid-embed".to_string(),
        ),
        ("LOCAL_RAG_EMBEDDING_DIMENSIONS", "16".to_string()),
        ("LOCAL_RAG_EMBEDDING_MODEL_SHA256", "d".repeat(64)),
        ("LOCAL_RAG_LLAMA_BASE_URL", loopback),
        ("LOCAL_RAG_RERANKER_BASE_URL", String::new()),
        ("LOCAL_RAG_RERANKER_MODEL", String::new()),
    ]);

    // 1. Initial reindex embeds both chunks.
    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "reindex"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nativeSync"]["incremental"], false);
    assert_eq!(body["nativeSync"]["embeddedVectors"], 2);
    assert_eq!(body["nativeSync"]["reusedVectors"], 0);
    assert_eq!(body["localRag"]["incremental"], true);
    assert_eq!(body["localRag"]["hybridSearch"], "local_bm25+dense");
    let calls_after_first = embed_calls.load(Ordering::Relaxed);
    assert_eq!(calls_after_first, 1);

    // 2. Second reindex reuses unchanged digests with zero embedding calls.
    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "reindex"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nativeSync"]["incremental"], true);
    assert_eq!(body["nativeSync"]["reusedVectors"], 2);
    assert_eq!(body["nativeSync"]["embeddedVectors"], 0);
    assert_eq!(embed_calls.load(Ordering::Relaxed), calls_after_first);

    // 3. Add one doc and remove one doc -> incremental sync embeds 1 and prunes 1.
    std::fs::remove_file(cache.join("doc_a.json")).unwrap();
    write_doc(
        "doc_c",
        "backup.md",
        "Age encryption streams ciphertext blocks.",
    );
    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "reindex"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nativeSync"]["incremental"], true);
    assert_eq!(body["nativeSync"]["reusedVectors"], 1);
    assert_eq!(body["nativeSync"]["embeddedVectors"], 1);
    assert_eq!(body["nativeSync"]["prunedVectors"], 1);

    // 4. Hybrid BM25+dense RRF puts exact error-code match first despite identical dense vectors.
    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/eval",
        Some(json!({
            "k": 1,
            "cases": [{"query": "ERR_FENCE_MISMATCH_409", "relevant": ["doc_b"]}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["eval"]["recallAtK"], 1.0);
    assert_eq!(body["eval"]["details"][0]["topSourceIds"], json!(["doc_b"]));

    // 5. Explicit `rebuild` forces full re-embedding.
    let (status, body) = call_rag(
        &app,
        "POST",
        "/api/rag/reindex",
        Some(json!({"action": "rebuild"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nativeSync"]["incremental"], false);
    assert_eq!(body["nativeSync"]["reusedVectors"], 0);
    assert_eq!(body["nativeSync"]["embeddedVectors"], 2);
}

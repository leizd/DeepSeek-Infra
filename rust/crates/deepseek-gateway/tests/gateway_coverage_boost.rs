use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use deepseek_gateway::background_workers::{
    backup_worker_tick, reconcile_durable_recovery_leases, recover_scheduler_orphans,
    run_automation_scheduler_tick, run_cache_cleanup_once, set_recovery_keeper_running,
};
use deepseek_gateway::backup_target_store::{
    TargetStore, TargetWriterGuard, append_catalog_entry_store, catalog_head_hash_store,
    catalog_state_store, commit_marker_rel_key, commit_slot_digest, fold_catalog_entries,
    inspect_store_age_header, latest_commit_store, list_backups_store, load_store_entries,
    object_digests_for_record, object_rel_key, open_target_store, previous_commit_hash_store,
    receipt_rel_key, record_remote_target_head_store, restore_hold_digests_store,
    target_generation_store,
};
use deepseek_gateway::mcp_hub::{MCP_PROTOCOL_VERSION, handle_mcp_bytes, handle_mcp_message};
use deepseek_gateway::request_preparation::{
    CATALOG_MODEL_IDS, native_model_catalog, prepare_chat_request, prepare_request,
};
use deepseek_gateway::resilience_federation_routes::{
    build_federation_snapshot, router as fed_router,
};
use deepseek_gateway::{a2a_control, create_production_app};
use deepseek_policy::backup_retention::chrono::{Duration as ChronoDuration, Utc};
use deepseek_protocol::generated::deepseek::agent::v1::a2a_task_control_server::{
    A2aTaskControl, A2aTaskControlServer,
};
use deepseek_protocol::generated::deepseek::agent::v1::agent_chat_scheduler_server::{
    AgentChatScheduler, AgentChatSchedulerServer,
};
use deepseek_protocol::generated::deepseek::agent::v1::{
    A2aExecutionRef, A2aFinishRequest, A2aListFilter, A2aSubmitRequest, A2aTaskList, A2aTaskRef,
    A2aTaskSnapshot, AgentChatPhase, AgentChatScheduleInput, AgentChatScheduleOutput,
    AgentChatTask,
};
use futures_util::stream;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request as TonicRequest, Response as TonicResponse, Status};
use tower::ServiceExt as _;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, String)]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut saved = Vec::with_capacity(vars.len());
        for (name, value) in vars {
            saved.push(((*name).to_string(), std::env::var(name).ok()));
            if value.is_empty() {
                unsafe { std::env::remove_var(name) };
            } else {
                unsafe { std::env::set_var(name, value) };
            }
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(old) => unsafe { std::env::set_var(name, old) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

struct TaskAbortGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for TaskAbortGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

#[tokio::test]
async fn resilience_federation_routes_and_snapshot() {
    assert!(build_federation_snapshot("", None, &[], None, "standard", "READY", None).is_err());
    assert!(
        build_federation_snapshot(
            "fleet-a",
            Some(&["".to_string()]),
            &[],
            None,
            "standard",
            "READY",
            None
        )
        .is_err()
    );
    let snap = build_federation_snapshot(
        "fleet-a",
        Some(&[
            "object-set-v1".to_string(),
            "receipt-v4".to_string(),
            "commit-v4".to_string(),
            "fastcdc-v3".to_string(),
        ]),
        &["az-1".to_string(), "az-2".to_string()],
        Some(42),
        "standard",
        "READY",
        Some("2026-11-30T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(snap["fleetId"], "fleet-a");
    assert_eq!(snap["status"], "OK");
    assert_eq!(snap["forecastHeadroom"], 42);
    assert_eq!(snap["costClass"], "standard");
    assert_eq!(snap["readiness"], "READY");

    // Incompatible wires yield INCOMPATIBLE status
    let incompat = build_federation_snapshot(
        "fleet-b",
        Some(&["object-set-v1".to_string(), "future-v9".to_string()]),
        &["az-1".to_string()],
        None,
        "economy",
        "DEGRADED",
        None,
    )
    .unwrap();
    assert_eq!(incompat["status"], "INCOMPATIBLE");

    let app = fed_router();
    let get_default = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/workspace/resilience/federation")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_default.status(), StatusCode::OK);
    let bytes = to_bytes(get_default.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["fleetId"], "local");

    let get_param = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/workspace/resilience/federation?fleetId=fleet-x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_param.status(), StatusCode::OK);

    let head_req = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/workspace/resilience/federation?fleetId=fleet-h")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_req.status(), StatusCode::OK);

    let post_req = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workspace/resilience/federation")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_req.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[test]
fn mcp_hub_protocol_tools_resources_and_prompts() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("README.md"),
        "needle text inside workspace\n",
    )
    .unwrap();
    let _env = EnvGuard::set(&[(
        "DEEPSEEK_INFRA_ROOT",
        tmp.path().to_string_lossy().into_owned(),
    )]);

    // Empty, invalid UTF-8, malformed JSON, & non-object return JSON-RPC errors with HTTP 200
    let (code, body) = handle_mcp_bytes(b"");
    assert_eq!(code, 200);
    assert_eq!(body.unwrap()["error"]["code"], -32600);

    let (code, body) = handle_mcp_bytes(&[0xff, 0xfe]);
    assert_eq!(code, 200);
    assert_eq!(body.unwrap()["error"]["code"], -32700);

    let (code, body) = handle_mcp_bytes(b"{not-json");
    assert_eq!(code, 200);
    assert_eq!(body.unwrap()["error"]["code"], -32700);

    let (code, body) = handle_mcp_bytes(b"[1,2]");
    assert_eq!(code, 200);
    assert_eq!(body.unwrap()["error"]["code"], -32600);

    // Notification returns 202 and None
    let (code, body) =
        handle_mcp_bytes(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert_eq!(code, 202);
    assert!(body.is_none());

    // Wrong version / unknown method
    let resp = handle_mcp_message(&json!({"jsonrpc": "1.0", "id": 1, "method": "ping"})).unwrap();
    assert_eq!(resp["error"]["code"], -32600);

    let resp =
        handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 2, "method": "unknown/x"})).unwrap();
    assert_eq!(resp["error"]["code"], -32601);

    let init =
        handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 3, "method": "initialize"})).unwrap();
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

    let ping = handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"})).unwrap();
    assert_eq!(ping["result"], json!({}));

    let tools =
        handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"})).unwrap();
    assert!(!tools["result"]["tools"].as_array().unwrap().is_empty());

    let res_list =
        handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 6, "method": "resources/list"}))
            .unwrap();
    assert!(
        !res_list["result"]["resources"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let res_ok = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "resources/read",
        "params": {"uri": "runtime://capabilities"}
    }))
    .unwrap();
    assert!(res_ok["result"]["contents"].is_array());

    let res_err = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "resources/read",
        "params": {"uri": "runtime://missing"}
    }))
    .unwrap();
    assert!(res_err["error"].is_object());

    let prompts =
        handle_mcp_message(&json!({"jsonrpc": "2.0", "id": 9, "method": "prompts/list"})).unwrap();
    assert!(!prompts["result"]["prompts"].as_array().unwrap().is_empty());

    let prompt_ok = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "prompts/get",
        "params": {"name": "slides-outline", "arguments": {"topic": "Rust migration", "audience": "engineers"}}
    }))
    .unwrap();
    assert!(prompt_ok["result"]["messages"].is_array());

    let prompt_err = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "prompts/get",
        "params": {"name": "no-such-prompt"}
    }))
    .unwrap();
    assert!(prompt_err["error"].is_object());

    // Tool call dispatch (calc / unknown tool)
    let tool_err = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": {"name": "nonexistent_tool", "arguments": {}}
    }))
    .unwrap();
    assert_eq!(tool_err["result"]["isError"], true);

    let calc_ok = handle_mcp_message(&json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "tools/call",
        "params": {"name": "calc", "arguments": {"expression": "6 * 7"}}
    }))
    .unwrap();
    assert!(calc_ok["result"]["content"].is_array());
}

#[test]
fn request_preparation_variants_and_errors() {
    let cat = native_model_catalog(1_700_000_000);
    assert_eq!(
        cat["data"].as_array().unwrap().len(),
        CATALOG_MODEL_IDS.len()
    );

    // Non-object & banned keys
    assert_eq!(
        prepare_request(&json!([])).unwrap_err().code,
        "invalid_request"
    );
    for banned in ["api_key", "local_base_url", "Authorization", "filePath"] {
        assert_eq!(
            prepare_request(&json!({
                banned: "x",
                "model": "deepseek-v4-pro",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap_err()
            .code,
            "invalid_request"
        );
    }

    // Unsupported model & aliases
    assert_eq!(
        prepare_request(&json!({"model": "", "messages": [{"role": "user", "content": "hi"}]}))
            .unwrap_err()
            .code,
        "unsupported_model"
    );
    assert_eq!(
        prepare_request(
            &json!({"model": "unknown-model", "messages": [{"role": "user", "content": "hi"}]})
        )
        .unwrap_err()
        .code,
        "unsupported_model"
    );
    let flash =
        prepare_request(&json!({"model": "fast", "messages": [{"role": "user", "content": "hi"}]}))
            .unwrap();
    assert_eq!(flash["model"], "deepseek-v4-flash");

    // Messages errors + multipart content
    assert_eq!(
        prepare_request(&json!({"model": "expert", "messages": []}))
            .unwrap_err()
            .code,
        "invalid_messages"
    );
    assert_eq!(
        prepare_request(&json!({"model": "expert", "messages": ["not-obj"]}))
            .unwrap_err()
            .code,
        "invalid_messages"
    );
    assert_eq!(
        prepare_request(
            &json!({"model": "expert", "messages": [{"role": "system", "content": "sys"}]})
        )
        .unwrap_err()
        .code,
        "missing_user_message"
    );
    assert_eq!(
        prepare_request(&json!({"model": "expert", "messages": [{"role": "user", "content": []}]}))
            .unwrap_err()
            .code,
        "invalid_message_content"
    );
    assert_eq!(
        prepare_request(
            &json!({"model": "expert", "messages": [{"role": "user", "content": [{"type": "text", "text": "  "}]}]})
        )
        .unwrap_err()
        .code,
        "invalid_message_content"
    );

    // >40 messages fails without contextSummary and passes with it
    let many: Vec<Value> = (0..41)
        .map(|i| json!({"role": "user", "content": format!("msg {i}")}))
        .collect();
    assert_eq!(
        prepare_request(&json!({"model": "expert", "messages": many}))
            .unwrap_err()
            .code,
        "context_compression_required"
    );
    let with_summary = prepare_chat_request(&json!({
        "model": "v4pro",
        "contextSummary": "prior summary",
        "messages": many,
        "stream": true,
        "tools": [{
            "type": "function",
            "function": {"name": "lookup", "description": "Look up", "parameters": {"type": "object"}}
        }],
        "tool_choice": "auto",
        "temperature": 0.7,
        "top_p": 0.9,
        "max_tokens": 512,
        "reasoning_effort": "medium",
        "thinking": {"type": "enabled"}
    }))
    .unwrap();
    assert_eq!(with_summary["stream"], true);
    assert_eq!(with_summary["thinking"]["type"], "enabled");

    // stream: true fails on prepare_request
    assert_eq!(
        prepare_request(&json!({
            "model": "expert",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .unwrap_err()
        .code,
        "invalid_request"
    );

    // Bounds errors
    for (field, bad_val, expected_code) in [
        ("temperature", json!(9.0), "invalid_temperature"),
        ("top_p", json!(2.0), "invalid_request"),
        ("max_tokens", json!(0), "invalid_max_tokens"),
        ("reasoning_effort", json!("extreme"), "invalid_request"),
        ("thinking", json!({"type": "disabled"}), "invalid_request"),
        ("stream", json!("yes"), "invalid_request"),
    ] {
        let mut req = json!({"model": "expert", "messages": [{"role": "user", "content": "hi"}]});
        req.as_object_mut()
            .unwrap()
            .insert(field.to_string(), bad_val);
        assert_eq!(prepare_chat_request(&req).unwrap_err().code, expected_code);
    }
}

struct MockA2aControl {
    polls: Arc<AtomicUsize>,
    tasks: Arc<Mutex<HashMap<String, String>>>,
}

#[tonic::async_trait]
impl A2aTaskControl for MockA2aControl {
    async fn submit(
        &self,
        request: TonicRequest<A2aSubmitRequest>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        let req = request.into_inner();
        let tid = format!("task_{}", req.agent_id);
        let state = "submitted";
        self.tasks
            .lock()
            .unwrap()
            .insert(tid.clone(), state.to_string());
        let public_task = json!({
            "id": tid,
            "contextId": req.context_id,
            "status": {"state": state},
            "artifactChunks": [],
            "history": [],
        });
        Ok(TonicResponse::new(A2aTaskSnapshot {
            task_id: tid,
            state: state.to_string(),
            revision: 1,
            public_task_json: serde_json::to_vec(&public_task).unwrap(),
            execution: None,
            fence: req.fence,
        }))
    }

    async fn get(
        &self,
        request: TonicRequest<A2aTaskRef>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        let tid = request.into_inner().task_id;
        if tid == "missing-task" {
            return Err(Status::not_found("task not found"));
        }
        let n = self.polls.fetch_add(1, Ordering::Relaxed);
        let state = if n == 0 && tid.contains("stream") {
            "working"
        } else {
            "completed"
        };
        let public_task = json!({
            "id": tid,
            "status": {"state": state},
            "artifactChunks": [],
            "history": [],
        });
        Ok(TonicResponse::new(A2aTaskSnapshot {
            task_id: tid,
            state: state.to_string(),
            revision: 2,
            public_task_json: serde_json::to_vec(&public_task).unwrap(),
            execution: None,
            fence: None,
        }))
    }

    async fn claim(
        &self,
        _request: TonicRequest<A2aTaskRef>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        Err(Status::failed_precondition(
            "background execution disabled in unit mock",
        ))
    }

    async fn renew(
        &self,
        _request: TonicRequest<A2aExecutionRef>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn finish(
        &self,
        _request: TonicRequest<A2aFinishRequest>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn cancel(
        &self,
        request: TonicRequest<A2aTaskRef>,
    ) -> Result<TonicResponse<A2aTaskSnapshot>, Status> {
        let tid = request.into_inner().task_id;
        let public_task = json!({
            "id": tid,
            "status": {"state": "canceled"},
            "artifactChunks": [],
            "history": [],
        });
        Ok(TonicResponse::new(A2aTaskSnapshot {
            task_id: tid,
            state: "canceled".to_string(),
            revision: 3,
            public_task_json: serde_json::to_vec(&public_task).unwrap(),
            execution: None,
            fence: None,
        }))
    }

    async fn list(
        &self,
        _request: TonicRequest<A2aListFilter>,
    ) -> Result<TonicResponse<A2aTaskList>, Status> {
        let public_task = json!({
            "id": "task_1",
            "status": {"state": "completed"},
            "artifactChunks": [],
            "history": [],
        });
        Ok(TonicResponse::new(A2aTaskList {
            tasks: vec![A2aTaskSnapshot {
                task_id: "task_1".to_string(),
                state: "completed".to_string(),
                revision: 1,
                public_task_json: serde_json::to_vec(&public_task).unwrap(),
                execution: None,
                fence: None,
            }],
        }))
    }
}

#[tokio::test]
async fn a2a_control_unconfigured_errors_and_mtls_grpc_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();

    // Unconfigured fallback & incomplete TLS config
    {
        let _env = EnvGuard::set(&[
            ("DEEPSEEK_A2A_CONTROL_URL", String::new()),
            ("DEEPSEEK_A2A_TLS_CA", String::new()),
            ("DEEPSEEK_A2A_TLS_SERVER_NAME", String::new()),
            ("DEEPSEEK_A2A_TLS_CERT", String::new()),
            ("DEEPSEEK_A2A_TLS_KEY", String::new()),
        ]);
        assert!(!a2a_control::configured());

        // Non-JSON / non-control methods delegate cleanly to local hub
        let resp_bad = a2a_control::handle_bytes(b"{bad", "orchestrator").await;
        assert!(resp_bad.status().is_success() || resp_bad.status().is_client_error());

        let resp_card = a2a_control::handle_bytes(
            br#"{"jsonrpc":"2.0","id":1,"method":"agent/authenticatedExtendedCard"}"#,
            "orchestrator",
        )
        .await;
        let _ = to_bytes(resp_card.into_body(), usize::MAX).await.unwrap();

        let resp_unconf = a2a_control::handle_bytes(
            br#"{"jsonrpc":"2.0","id":2,"method":"tasks/list","params":{}}"#,
            "orchestrator",
        )
        .await;
        let body = to_bytes(resp_unconf.into_body(), usize::MAX).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"]["code"], -32603);
    }

    // Full mTLS CA + Server + Client cert setup
    let mut authority = rcgen::CertificateParams::default();
    authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    authority.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let authority_key = rcgen::KeyPair::generate().unwrap();
    let authority = authority.self_signed(&authority_key).unwrap();

    let mut server = rcgen::CertificateParams::new(vec!["a2a.control.native".into()]).unwrap();
    server.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    server.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let server_key = rcgen::KeyPair::generate().unwrap();
    let server = server
        .signed_by(&server_key, &authority, &authority_key)
        .unwrap();

    let mut client = rcgen::CertificateParams::new(vec!["a2a-client".into()]).unwrap();
    client.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    client.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let client_key = rcgen::KeyPair::generate().unwrap();
    let client = client
        .signed_by(&client_key, &authority, &authority_key)
        .unwrap();

    let ca_file = tmp.path().join("ca.pem");
    let cert_file = tmp.path().join("client.pem");
    let key_file = tmp.path().join("client.key");
    std::fs::write(&ca_file, authority.pem()).unwrap();
    std::fs::write(&cert_file, client.pem()).unwrap();
    std::fs::write(&key_file, client_key.serialize_pem()).unwrap();

    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(server.pem(), server_key.serialize_pem()))
        .client_ca_root(Certificate::from_pem(authority.pem()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = stream::unfold(listener, |l| async move {
        Some((l.accept().await.map(|(s, _)| s), l))
    });
    let svc = MockA2aControl {
        polls: Arc::new(AtomicUsize::new(0)),
        tasks: Arc::new(Mutex::new(HashMap::new())),
    };
    let _srv_guard = TaskAbortGuard(Some(tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(tls)
            .unwrap()
            .add_service(A2aTaskControlServer::new(svc))
            .serve_with_incoming(incoming)
            .await;
    })));

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_A2A_CONTROL_URL",
            format!("https://127.0.0.1:{port}"),
        ),
        (
            "DEEPSEEK_A2A_TLS_CA",
            ca_file.to_string_lossy().into_owned(),
        ),
        (
            "DEEPSEEK_A2A_TLS_SERVER_NAME",
            "a2a.control.native".to_string(),
        ),
        (
            "DEEPSEEK_A2A_TLS_CERT",
            cert_file.to_string_lossy().into_owned(),
        ),
        (
            "DEEPSEEK_A2A_TLS_KEY",
            key_file.to_string_lossy().into_owned(),
        ),
    ]);
    assert!(a2a_control::configured());

    // message/send empty text error -> -32602
    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":1,"method":"message/send","params":{"message":{"parts":[{"text":""}]}}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        -32602
    );

    // message/send valid -> Submit
    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":2,"method":"message/send","params":{"contextId":"ctx-1","message":{"parts":[{"kind":"text","text":"hello a2a"}]}}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        parsed["result"]["id"], "task_orchestrator",
        "unexpected: {parsed}"
    );

    // tasks/list, tasks/get (found + missing + empty id), tasks/cancel
    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":3,"method":"tasks/list","params":{"limit":10}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["result"]["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":4,"method":"tasks/get","params":{"id":""}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        -32602
    );

    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":5,"method":"tasks/get","params":{"id":"missing-task"}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        -32001
    );

    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":6,"method":"tasks/cancel","params":{"id":"task_orchestrator"}}"#,
        "orchestrator",
    )
    .await;
    let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["result"]["status"]["state"],
        "canceled"
    );

    // message/stream + tasks/resubscribe SSE streams
    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":7,"method":"message/stream","params":{"message":{"parts":[{"kind":"text","text":"stream-run"}]}}}"#,
        "orchestrator",
    )
    .await;
    let stream_bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&stream_bytes).contains("task_orchestrator"));

    let r = a2a_control::handle_bytes(
        br#"{"jsonrpc":"2.0","id":8,"method":"tasks/resubscribe","params":{"id":"task_resub"}}"#,
        "orchestrator",
    )
    .await;
    let stream_bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&stream_bytes).contains("completed"));
}

#[test]
fn backup_target_store_filesystem_crud_catalog_and_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = EnvGuard::set(&[
        ("DEEPSEEK_INFRA_ROOT", root.to_string_lossy().into_owned()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
    ]);

    let managed = open_target_store("managed-local", true).unwrap();
    assert_eq!(managed.kind(), "filesystem");
    let store = TargetStore::Filesystem {
        target_id: "fs-unit".to_string(),
        root: root.join("fs-store"),
    };
    assert_eq!(store.target_id(), "fs-unit");
    assert_eq!(store.kind(), "filesystem");
    assert!(store.filesystem_root().is_some());
    assert!(!store.display_name().is_empty());
    assert_eq!(store.check_liveness()["status"], "unavailable");
    std::fs::create_dir_all(root.join("fs-store")).unwrap();
    assert_eq!(store.check_liveness()["status"], "available");
    assert!(store.probe_capabilities().is_ok());

    // Object put/stat/get/overwrite/delete
    let (_secret, recipient) = deepseek_policy::backup_unlock::ephemeral_identity();
    let encrypted = deepseek_policy::backup_unlock::encrypt_bytes_to_recipients(
        b"age-encrypted-backup-payload",
        &[recipient],
    )
    .unwrap();
    let data = encrypted.as_slice();
    let digest = sha256_hex(data);
    assert!(
        store
            .put_bytes_if_absent(
                "objects/bad.bin",
                data,
                Some("deadbeef"),
                "application/octet-stream"
            )
            .is_err()
    );
    let obj_key = object_rel_key(&digest);
    let put = store
        .put_bytes_if_absent(&obj_key, data, Some(&digest), "application/octet-stream")
        .unwrap();
    assert!(store.exists(&obj_key).unwrap());
    assert!(store.stat(&obj_key).unwrap().is_some());
    assert_eq!(store.get_bytes(&obj_key, 0, None).unwrap().unwrap(), data);
    assert_eq!(
        store.get_bytes(&obj_key, 0, Some(3)).unwrap().unwrap(),
        b"age"
    );
    assert!(inspect_store_age_header(&store, &obj_key).unwrap());
    assert!(inspect_store_age_header(&store, "objects/missing.bin").is_err());

    // put_bytes_if_absent idempotency + conflict, put_bytes_if_match mismatch + success
    let idemp = store
        .put_bytes_if_absent(&obj_key, data, None, "application/octet-stream")
        .unwrap();
    assert!(!idemp.created);
    assert!(
        store
            .put_bytes_if_absent(
                &obj_key,
                b"conflict-bytes",
                None,
                "application/octet-stream"
            )
            .is_err()
    );
    assert!(
        store
            .put_bytes_if_match(
                &obj_key,
                b"new",
                "wrong-etag",
                None,
                "application/octet-stream"
            )
            .is_err()
    );
    let updated = store
        .put_bytes_if_match(&obj_key, b"plain-updated", &put.etag, None, "text/plain")
        .unwrap();
    assert!(inspect_store_age_header(&store, &obj_key).is_err());
    assert!(
        !store
            .delete_if_match(&obj_key, Some("wrong-etag"))
            .unwrap_or(false)
    );
    assert!(
        store
            .delete_if_match(&obj_key, Some(&updated.etag))
            .unwrap()
    );

    // JSON helpers + list pagination + holds
    let json_put = store
        .put_json_if_absent("meta/info.json", &json!({"v": 1}))
        .unwrap();
    assert_eq!(store.read_json("meta/info.json").unwrap().unwrap()["v"], 1);
    let _ = store
        .put_json_if_match("meta/info.json", &json!({"v": 2}), &json_put.etag)
        .unwrap();

    let active_exp = (Utc::now() + ChronoDuration::hours(2)).to_rfc3339();
    let expired_exp = (Utc::now() - ChronoDuration::hours(48)).to_rfc3339();
    let d_active = sha256_hex(b"held-obj");
    let d_active_item = sha256_hex(b"held-obj-item");
    let d_expired = sha256_hex(b"expired-obj");
    let _ = store
        .put_json_if_absent(
            "holds/restore/h1.json",
            &json!({
                "expiresAt": active_exp,
                "objectDigest": d_active.clone(),
                "objects": [{"digest": d_active_item.clone()}],
            }),
        )
        .unwrap();
    let _ = store
        .put_json_if_absent(
            "holds/repair/h2.json",
            &json!({"expiresAt": expired_exp, "objectDigest": d_expired.clone()}),
        )
        .unwrap();
    let holds = restore_hold_digests_store(&store, Utc::now());
    assert!(holds.contains(&d_active));
    assert!(holds.contains(&d_active_item));
    assert!(!holds.contains(&d_expired));

    let page = store.list_objects("", None, 1).unwrap();
    assert_eq!(page.objects.len(), 1);
    assert!(store.list_all_objects("holds/").unwrap().len() >= 2);

    // Writer lease + catalog append + fold + commit marker helpers
    let mut lease = TargetWriterGuard::acquire_adhoc(&store).unwrap();
    assert!(lease.fencing_token() >= 1);
    assert!(lease.assert_owned().is_ok());
    assert!(lease.renew().is_ok());
    let now_s = Utc::now().to_rfc3339();
    let rec = json!({
        "backupId": "bk_fs_1",
        "policyId": "pol_1",
        "createdAt": now_s,
        "controlObjectDigest": d_active,
        "objects": [{"digest": d_active, "size": 10}],
    });
    assert!(!object_digests_for_record(&rec).is_empty());
    let _ = append_catalog_entry_store(&store, "receipt", &rec, &mut lease, &now_s).unwrap();
    let _ = append_catalog_entry_store(
        &store,
        "pin",
        &json!({"backupId": "bk_fs_1", "pinned": true}),
        &mut lease,
        &now_s,
    )
    .unwrap();
    let _ = append_catalog_entry_store(
        &store,
        "trash",
        &json!({"backupId": "bk_fs_1", "trashedAt": now_s}),
        &mut lease,
        &now_s,
    )
    .unwrap();
    let _ = append_catalog_entry_store(
        &store,
        "restore-trash",
        &json!({"backupId": "bk_fs_1", "restoredAt": now_s}),
        &mut lease,
        &now_s,
    )
    .unwrap();
    assert!(list_backups_store(&store, None).unwrap().len() == 1);
    let _ = append_catalog_entry_store(
        &store,
        "delete",
        &json!({"backupId": "bk_fs_1", "deletedAt": now_s}),
        &mut lease,
        &now_s,
    )
    .unwrap();
    lease.release();

    let entries = load_store_entries(&store).unwrap();
    assert_eq!(entries.len(), 5);
    assert!(list_backups_store(&store, None).unwrap().is_empty());
    let folded = fold_catalog_entries(&entries).unwrap();
    assert_eq!(folded["bk_fs_1"]["deleted"], true);
    let state = catalog_state_store(&store).unwrap();
    assert_eq!(state["bk_fs_1"]["deleted"], true);
    assert!(!catalog_head_hash_store(&store).unwrap().is_empty());
    let _ = (
        record_remote_target_head_store(&store, 1, "abc"),
        latest_commit_store(&store),
        target_generation_store(&store),
        previous_commit_hash_store(&store),
        receipt_rel_key("bk_fs_1"),
        commit_slot_digest("2026-11-30T00:00Z"),
        commit_marker_rel_key("pol_1", "2026-11-30T00:00Z"),
    );
}

#[test]
fn background_workers_execution_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = EnvGuard::set(&[
        ("DEEPSEEK_INFRA_ROOT", root.to_string_lossy().into_owned()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
    ]);

    // Seed cache dirs & stale request queue DB for orphan recovery
    std::fs::create_dir_all(root.join(".file-cache")).unwrap();
    std::fs::write(root.join(".file-cache/entry.bin"), b"stale").unwrap();
    std::fs::create_dir_all(root.join(".search-cache")).unwrap();
    std::fs::write(root.join(".search-cache/old.json"), br#"{"expiresAt":0}"#).unwrap();
    assert!(run_cache_cleanup_once(root));

    std::fs::create_dir_all(root.join(".request-queue")).unwrap();
    let qdb = root.join(".request-queue/queue.sqlite3");
    {
        let conn = Connection::open(&qdb).unwrap();
        conn.execute_batch(
            "CREATE TABLE request_queue_items (
                queue_id TEXT PRIMARY KEY,
                kind TEXT,
                attempt_count INTEGER,
                status TEXT,
                last_error TEXT,
                updated_at REAL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO request_queue_items VALUES ('q-orphan-1', 'chat', 2, 'running', NULL, 0.0)",
            [],
        )
        .unwrap();
    }
    assert_eq!(recover_scheduler_orphans(root), 1);

    set_recovery_keeper_running(root, true);
    let _ = reconcile_durable_recovery_leases(root, Some(1_700_000_000), 0, Some(true)).unwrap();
    set_recovery_keeper_running(root, false);

    assert!(run_automation_scheduler_tick(Some(1_700_000_000)).is_ok());
    assert!(backup_worker_tick(root, Some("inst-worker-1"), Some(1_700_000_000)).is_ok());
}

struct MockAgentScheduler {
    calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl AgentChatScheduler for MockAgentScheduler {
    async fn evaluate(
        &self,
        request: TonicRequest<AgentChatScheduleInput>,
    ) -> Result<TonicResponse<AgentChatScheduleOutput>, Status> {
        let input = request.into_inner();
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        let plan = vec![
            AgentChatTask {
                role: "researcher".to_string(),
                task: "Inspect evidence".to_string(),
                depends_on: Vec::new(),
                attempt: 1,
            },
            AgentChatTask {
                role: "critic".to_string(),
                task: "Review risks".to_string(),
                depends_on: vec!["researcher".to_string()],
                attempt: 1,
            },
        ];
        let (execute, completed_roles, phase) = match n {
            0 => (Vec::new(), Vec::new(), AgentChatPhase::Workers as i32),
            1 => (
                vec![plan[0].clone()],
                Vec::new(),
                AgentChatPhase::Workers as i32,
            ),
            2 => (
                vec![plan[1].clone()],
                vec!["researcher".to_string()],
                AgentChatPhase::Workers as i32,
            ),
            3 => (
                vec![AgentChatTask {
                    role: "researcher".to_string(),
                    task: "Refine summary".to_string(),
                    depends_on: Vec::new(),
                    attempt: 2,
                }],
                vec!["critic".to_string()],
                AgentChatPhase::Revision as i32,
            ),
            _ => (
                Vec::new(),
                vec!["researcher".to_string(), "critic".to_string()],
                AgentChatPhase::Synthesis as i32,
            ),
        };
        let used_tokens: u64 = input.outcomes.iter().map(|o| o.tokens).sum();
        Ok(TonicResponse::new(AgentChatScheduleOutput {
            plan,
            execute,
            completed_roles,
            phase,
            token_limit: 50_000,
            used_tokens,
            timeout_seconds: 30,
            budget_exhausted: false,
            authoritative: true,
        }))
    }
}

async fn mock_openai_sse() -> Response {
    let s = concat!(
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"reasoning step\"}}]}\n\n",
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"tasks\\\":[{\\\"role\\\":\\\"researcher\\\",\\\"task\\\":\\\"Inspect\\\"}],\\\"summary\\\":\\\"Mock summary\\\",\\\"evidence\\\":[\\\"ev1\\\"],\\\"risks\\\":[],\\\"needs_revision\\\":false}\"}}]}\n\n",
        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20,\"total_tokens\":30}}\n\n",
        "data: [DONE]\n\n"
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        s,
    )
        .into_response()
}

#[tokio::test]
async fn chat_multi_agent_end_to_end_stream_and_scheduler_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let static_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(static_dir.path().join("ui")).unwrap();
    std::fs::write(static_dir.path().join("ui/index.html"), "<!doctype html>").unwrap();
    std::fs::write(tmp.path().join(".auth-token"), "chat-multi-agent-token").unwrap();

    // Unconfigured scheduler fails closed with 503
    {
        let _env = EnvGuard::set(&[
            (
                "DEEPSEEK_INFRA_ROOT",
                tmp.path().to_string_lossy().into_owned(),
            ),
            ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
            ("AUTH_TOKEN", "chat-multi-agent-token".to_string()),
            ("DEEPSEEK_GO_CONTROL_URL", String::new()),
            ("GO_CONTROL_ADDR", String::new()),
            ("DEEPSEEK_API_KEY", "sk-test-multi".to_string()),
        ]);
        let app = create_production_app(static_dir.path()).unwrap();
        let body = r#"{"model":"deepseek-v4-pro","messages":[{"role":"user","content":"Analyze"}],"agentMode":true,"stream":true}"#;
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/chat")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, "Bearer chat-multi-agent-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // Start mock AgentChatScheduler gRPC + mock OpenAI SSE HTTP server
    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_port = grpc_listener.local_addr().unwrap().port();
    let incoming = stream::unfold(grpc_listener, |l| async move {
        Some((l.accept().await.map(|(s, _)| s), l))
    });
    let sched_calls = Arc::new(AtomicUsize::new(0));
    let _grpc_guard = TaskAbortGuard(Some(tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(AgentChatSchedulerServer::new(MockAgentScheduler {
                calls: sched_calls,
            }))
            .serve_with_incoming(incoming)
            .await;
    })));

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_app = Router::new().route("/chat/completions", post(mock_openai_sse));
    let _http_guard = TaskAbortGuard(Some(tokio::spawn(async move {
        let _ = axum::serve(http_listener, http_app).await;
    })));

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            tmp.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("AUTH_TOKEN", "chat-multi-agent-token".to_string()),
        (
            "DEEPSEEK_GO_CONTROL_URL",
            format!("http://127.0.0.1:{grpc_port}/"),
        ),
        (
            "DEEPSEEK_INTERNAL_BEARER",
            "test-internal-bearer-token-32-chars-minimum".to_string(),
        ),
        (
            "DEEPSEEK_API_URL",
            format!("http://127.0.0.1:{http_port}/chat/completions"),
        ),
        ("DEEPSEEK_API_KEY", "sk-test-multi".to_string()),
    ]);

    let app = create_production_app(static_dir.path()).unwrap();
    let body = r#"{"model":"deepseek-v4-pro","messages":[{"role":"user","content":"Analyze X"}],"agentMode":true,"stream":true}"#;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/chat")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, "Bearer chat-multi-agent-token")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, body.len().to_string())
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let stream_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let stream_text = String::from_utf8_lossy(&stream_bytes);
    assert!(
        stream_text.contains("\"agentOutputs\""),
        "missing done payload: {stream_text}"
    );
    assert!(
        stream_text.contains("\"agent_reset\""),
        "missing revision reset event"
    );
}

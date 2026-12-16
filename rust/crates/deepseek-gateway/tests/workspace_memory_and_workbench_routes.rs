//! End-to-end HTTP integration tests for Direction 4 workbench routes:
//! - Memory 2.0 Knowledge Graph (`GET /api/memory/graph`, `POST /api/memory/graph/rebuild`,
//!   `POST /api/memory/graph/conflicts/resolve`, `GET /api/memory/:memory_id/traceback`)
//! - Fleet Federation Topology (`GET /api/workspace/federation/topology`,
//!   `POST /api/workspace/federation/peers`, `POST /api/workspace/federation/peers/:fleet_id/transition`)
//! - Eval & Benchmark Dashboard (`GET /api/eval/dashboard`)

use std::sync::{Mutex, MutexGuard};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "workbench-routes-test-token";
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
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
                Some(v) => unsafe { std::env::set_var(name, v) },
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
    fn new(runtime_mode: &str) -> Self {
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
            ("DEEPSEEK_RUNTIME_MODE", runtime_mode.to_string()),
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

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        let req = match body {
            Some(payload) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
            None => {
                builder = builder.header(header::ACCEPT, "application/json");
                builder.body(Body::empty()).unwrap()
            }
        };
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, parsed)
    }
}

#[tokio::test]
async fn default_mode_serves_read_routes_and_refuses_mutations_fail_closed() {
    let fix = Fixture::new("");

    let (graph_status, graph_body) = fix
        .call(
            "GET",
            "/api/memory/graph?includeDecayed=false&halfLifeScale=1.0",
            None,
        )
        .await;
    assert_eq!(graph_status, StatusCode::OK);
    assert_eq!(graph_body["ok"], true);
    assert_eq!(graph_body["schemaVersion"], "memory-graph-v2");
    assert!(!fix.root.path().join(".memory").exists());

    let (rebuild_status, rebuild_body) = fix.call("POST", "/api/memory/graph/rebuild", None).await;
    assert_eq!(rebuild_status, StatusCode::CONFLICT);
    assert_eq!(rebuild_body["code"], "NATIVE_MEMORY_WRITE_NOT_OWNED");

    let (resolve_status, resolve_body) = fix
        .call(
            "POST",
            "/api/memory/graph/conflicts/resolve",
            Some(json!({"conflictId": "cnf_1", "strategy": "dismiss"})),
        )
        .await;
    assert_eq!(resolve_status, StatusCode::CONFLICT);
    assert_eq!(resolve_body["code"], "NATIVE_MEMORY_WRITE_NOT_OWNED");

    let (trace_status, _) = fix
        .call("GET", "/api/memory/mem_missing/traceback", None)
        .await;
    assert_eq!(trace_status, StatusCode::NOT_FOUND);

    let (topo_status, topo_body) = fix
        .call("GET", "/api/workspace/federation/topology", None)
        .await;
    assert_eq!(topo_status, StatusCode::OK);
    assert_eq!(topo_body["schemaVersion"], "federation-topology-v1");
    assert_eq!(topo_body["summary"]["readiness"], "LOCAL_ONLY");
    assert!(!fix.root.path().join(".federation").exists());

    let (pin_status, pin_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers",
            Some(json!({"fleetId": "fleet-a", "endpoint": "https://a.example.com"})),
        )
        .await;
    assert_eq!(pin_status, StatusCode::CONFLICT);
    assert_eq!(pin_body["code"], "NATIVE_FEDERATION_WRITE_NOT_OWNED");

    let (trans_status, trans_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers/fleet-a/transition",
            Some(json!({"action": "revoke"})),
        )
        .await;
    assert_eq!(trans_status, StatusCode::CONFLICT);
    assert_eq!(trans_body["code"], "NATIVE_FEDERATION_WRITE_NOT_OWNED");

    let (eval_status, eval_body) = fix.call("GET", "/api/eval/dashboard", None).await;
    assert_eq!(eval_status, StatusCode::OK);
    assert_eq!(eval_body["schemaVersion"], "eval-dashboard-v1");
    assert_eq!(eval_body["overallStatus"], "UNAVAILABLE");
}

#[tokio::test]
async fn python_disabled_executes_memory_graph_federation_and_eval_dashboard_lifecycles() {
    let fix = Fixture::new("python_disabled");

    // 1. Seed two conflicting memories via native memory API (saved as `fact`
    // so legacy preference-key pre-check does not block insertion; Memory 2.0
    // graph still detects the structured `prefers_framework` React vs Vue conflict).
    let (add1_status, add1_body) = fix
        .call(
            "POST",
            "/api/memory",
            Some(json!({"action": "add", "content": "前端框架偏好使用 React", "category": "fact", "scope": "global"})),
        )
        .await;
    assert_eq!(add1_status, StatusCode::OK);
    let m1_id = add1_body["memory"]["memoryId"]
        .as_str()
        .unwrap()
        .to_string();

    let (add2_status, add2_body) = fix
        .call(
            "POST",
            "/api/memory",
            Some(json!({"action": "add", "content": "前端框架改用 Vue", "category": "fact", "scope": "global"})),
        )
        .await;
    assert_eq!(add2_status, StatusCode::OK);
    let m2_id = add2_body["memory"]["memoryId"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Rebuild graph & detect React vs Vue conflict
    let (rebuild_status, rebuilt) = fix.call("POST", "/api/memory/graph/rebuild", None).await;
    assert_eq!(rebuild_status, StatusCode::OK);
    assert!(fix.root.path().join(".memory/graph.json").is_file());
    let conflict_id = rebuilt["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["predicate"] == "prefers_framework")
        .unwrap()["conflictId"]
        .as_str()
        .unwrap()
        .to_string();

    // Invalid payload to resolve returns 400
    let (bad_resolve_status, _) = fix
        .call(
            "POST",
            "/api/memory/graph/conflicts/resolve",
            Some(json!({})),
        )
        .await;
    assert_eq!(bad_resolve_status, StatusCode::BAD_REQUEST);

    // Resolve via supersede
    let (resolve_status, resolved) = fix
        .call(
            "POST",
            "/api/memory/graph/conflicts/resolve",
            Some(json!({
                "conflictId": conflict_id,
                "strategy": "supersede",
                "keepMemoryId": m1_id,
                "replaceIds": [m2_id]
            })),
        )
        .await;
    assert_eq!(resolve_status, StatusCode::OK);
    assert_eq!(resolved["summary"]["openConflictCount"], 0);
    assert_eq!(resolved["supersedes"].as_array().unwrap().len(), 1);

    // Traceback explains kept memory provenance
    let (trace_status, trace_body) = fix
        .call("GET", &format!("/api/memory/{m1_id}/traceback"), None)
        .await;
    assert_eq!(trace_status, StatusCode::OK);
    assert_eq!(trace_body["memoryId"], m1_id);
    assert_eq!(trace_body["supersedes"].as_array().unwrap().len(), 1);

    // 3. Federation zero-TOFU pin -> verify -> activate
    let (bad_pin_status, bad_pin_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers",
            Some(json!({"fleetId": "fleet-eu", "endpoint": "https://eu.example.com"})),
        )
        .await;
    assert_eq!(bad_pin_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_pin_body["code"], "FEDERATION_PEER_ROOT_PIN_REQUIRED");

    let (pin_status, pin_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers",
            Some(json!({
                "fleetId": "fleet-eu",
                "displayName": "EU Offsite",
                "endpoint": "https://eu.example.com:8443",
                "expectedRootFingerprint": "aaaa1111aaaa1111aaaa1111aaaa1111",
                "custodyMode": "RECOVERY_CAPABLE",
                "failureDomainMetadata": {
                    "provider": "hetzner",
                    "region": "eu-central",
                    "jurisdiction": "EU",
                    "siteClass": "offsite"
                }
            })),
        )
        .await;
    assert_eq!(pin_status, StatusCode::OK);
    assert_eq!(pin_body["peer"]["state"], "PENDING");

    let (verify_status, verify_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers/fleet-eu/transition",
            Some(json!({
                "action": "verify",
                "observedRootFingerprint": "aaaa1111aaaa1111aaaa1111aaaa1111"
            })),
        )
        .await;
    assert_eq!(verify_status, StatusCode::OK);
    assert_eq!(verify_body["peer"]["state"], "VERIFIED");

    let (act_status, act_body) = fix
        .call(
            "POST",
            "/api/workspace/federation/peers/fleet-eu/transition",
            Some(json!({"action": "activate"})),
        )
        .await;
    assert_eq!(act_status, StatusCode::OK);
    assert_eq!(act_body["peer"]["state"], "ACTIVE");
    assert_eq!(
        act_body["topology"]["summary"]["readiness"],
        "RECOVERY_READY"
    );

    // 4. Eval dashboard reads checked-in report JSONs
    let reports_dir = fix.root.path().join("evals/reports");
    std::fs::create_dir_all(&reports_dir).unwrap();
    std::fs::write(
        reports_dir.join("latest.json"),
        json!({"status": "PASS", "rag": {"recallAt5": 1.0, "mrr": 0.95}}).to_string(),
    )
    .unwrap();
    let (eval_status, eval_body) = fix.call("GET", "/api/eval/dashboard", None).await;
    assert_eq!(eval_status, StatusCode::OK);
    assert_eq!(eval_body["overallStatus"], "PASS");
    assert_eq!(eval_body["summary"]["ragRecallAt5"], 1.0);
}

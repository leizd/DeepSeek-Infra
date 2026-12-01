//! Comprehensive native tests for `deepseek-federation-node`:
//! 1. CLI/env/stdin/bind fail-closed startup checks against the real binary
//! 2. Axum operator loopback + constant-time token + component size/length checks
//! 3. Full two-fleet (HTTP -> HTTPS+TLS) bilateral ceremony against S3/MockS3
//!    covering readiness, challenge, ingress grant, declaration, streaming
//!    upload, reconcile, Receipt v4/Commit v4 publish, replica attestation,
//!    durability ledger, recovery-capable DR drill, and DR attestation verify.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use deepseek_federation::create_fleet_signer_material;
use deepseek_gateway::axum::Router;
use deepseek_gateway::axum::body::{Body, Bytes};
use deepseek_gateway::axum::extract::{ConnectInfo, Path as AxumPath, RawQuery, State};
use deepseek_gateway::axum::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header,
};
use deepseek_gateway::axum::response::Response;
use deepseek_gateway::axum::routing::any;
use deepseek_gateway::create_production_app;
use deepseek_gateway::reqwest::{self, Certificate};
use deepseek_gateway::tower::ServiceExt as _;
use deepseek_policy::backup_retention::chrono::{Duration as ChronoDuration, Utc};
use deepseek_policy::backup_unlock::ephemeral_identity;
use deepseek_worker::federation_node::NODE_CONFIG_SCHEMA;
use deepseek_worker::federation_node::custody_dr::FEDERATED_DURABILITY_STATUS_SCHEMA;
use deepseek_worker::federation_node::http::{
    MAX_FEDERATION_COMPONENT_BYTES, OPERATOR_TOKEN_HEADER, create_federation_router,
    load_tls_acceptor, serve_federation_listener,
};
use deepseek_worker::federation_node::load_federation_node;
use deepseek_worker::federation_node::trust::PeerTrustRegistry;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const GW_TOKEN: &str = "federation-test-gateway-token";
const OP_TOKEN_A: &str = "operator-token-fleet-a-480";
const OP_TOKEN_B: &str = "operator-token-fleet-b-480";
const SIGNER_PASS: &str = "federation-signer-passphrase-480";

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
                Some(v) => unsafe { std::env::set_var(name, v) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Clone)]
struct MockObj {
    bytes: Vec<u8>,
    etag: String,
    meta_sha256: Option<String>,
    checksum_sha256: String,
}

#[derive(Default)]
struct MockUpload {
    meta_sha256: Option<String>,
    parts: BTreeMap<u32, Vec<u8>>,
}

#[derive(Default)]
struct MockS3State {
    objects: HashMap<String, MockObj>,
    uploads: HashMap<String, MockUpload>,
    next_upload_seq: u64,
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn b64_sha256(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(data))
}

fn http_now_date() -> String {
    Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for part in query.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if percent_decode(k) == name {
            return Some(percent_decode(v));
        }
    }
    None
}

fn has_query_flag(query: &str, name: &str) -> bool {
    query
        .split('&')
        .any(|p| p.split_once('=').unwrap_or((p, "")).0 == name)
}

fn escape_xml(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn s3_resp(status: StatusCode, headers: Vec<(&'static str, String)>, body: Vec<u8>) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(header::DATE, http_now_date());
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            b = b.header(name, val);
        }
    }
    b.body(Body::from(body)).unwrap()
}

async fn mock_s3_bucket(
    State(state): State<Arc<Mutex<MockS3State>>>,
    method: Method,
    AxumPath(_bucket): AxumPath<String>,
    RawQuery(raw_q): RawQuery,
) -> Response {
    let query = raw_q.unwrap_or_default();
    let guard = state.lock().unwrap();
    if method == Method::GET && has_query_flag(&query, "versioning") {
        return s3_resp(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
        );
    }
    if method == Method::GET && query_param(&query, "list-type").as_deref() == Some("2") {
        let prefix = query_param(&query, "prefix").unwrap_or_default();
        let max_keys: usize = query_param(&query, "max-keys")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        let cont = query_param(&query, "continuation-token");
        let mut keys: Vec<String> = guard
            .objects
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.sort();
        let start = cont
            .as_deref()
            .and_then(|t| keys.iter().position(|k| k == t).map(|i| i + 1))
            .unwrap_or(0);
        let end = (start + max_keys).min(keys.len());
        let slice = &keys[start..end];
        let truncated = end < keys.len();
        let mut xml = format!(
            "<ListBucketResult><IsTruncated>{}</IsTruncated>",
            if truncated { "true" } else { "false" }
        );
        if truncated {
            if let Some(last) = slice.last() {
                xml.push_str(&format!(
                    "<NextContinuationToken>{}</NextContinuationToken>",
                    escape_xml(last)
                ));
            }
        }
        for k in slice {
            let obj = &guard.objects[k];
            xml.push_str(&format!(
                "<Contents><Key>{}</Key><Size>{}</Size><ETag>{}</ETag></Contents>",
                escape_xml(k),
                obj.bytes.len(),
                escape_xml(&obj.etag)
            ));
        }
        xml.push_str("</ListBucketResult>");
        return s3_resp(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            xml.into_bytes(),
        );
    }
    s3_resp(StatusCode::NOT_FOUND, vec![], Vec::new())
}

async fn mock_s3_object(
    State(state): State<Arc<Mutex<MockS3State>>>,
    method: Method,
    AxumPath((_bucket, key)): AxumPath<(String, String)>,
    RawQuery(raw_q): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let query = raw_q.unwrap_or_default();
    let hdr = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
    };
    let mut guard = state.lock().unwrap();
    if method == Method::POST && has_query_flag(&query, "uploads") {
        guard.next_upload_seq += 1;
        let up_id = format!("up-{}", guard.next_upload_seq);
        guard.uploads.insert(
            up_id.clone(),
            MockUpload {
                meta_sha256: hdr("x-amz-meta-sha256"),
                parts: BTreeMap::new(),
            },
        );
        let xml = format!(
            "<InitiateMultipartUploadResult><UploadId>{}</UploadId></InitiateMultipartUploadResult>",
            escape_xml(&up_id)
        );
        return s3_resp(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            xml.into_bytes(),
        );
    }
    if method == Method::POST {
        if let Some(up_id) = query_param(&query, "uploadId") {
            if hdr("if-none-match").as_deref() == Some("*") && guard.objects.contains_key(&key) {
                return s3_resp(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
            }
            let Some(up) = guard.uploads.remove(&up_id) else {
                return s3_resp(StatusCode::NOT_FOUND, vec![], Vec::new());
            };
            let mut combined = Vec::new();
            for (_, part) in up.parts {
                combined.extend_from_slice(&part);
            }
            let etag = format!("\"{}\"", sha256_hex(&combined));
            let csum = b64_sha256(&combined);
            guard.objects.insert(
                key,
                MockObj {
                    bytes: combined,
                    etag: etag.clone(),
                    meta_sha256: up.meta_sha256,
                    checksum_sha256: csum,
                },
            );
            let xml = format!(
                "<CompleteMultipartUploadResult><ETag>{}</ETag></CompleteMultipartUploadResult>",
                escape_xml(&etag)
            );
            return s3_resp(
                StatusCode::OK,
                vec![("etag", etag), ("content-type", "application/xml".into())],
                xml.into_bytes(),
            );
        }
    }
    match method {
        Method::PUT => {
            if let (Some(up_id), Some(pnum)) = (
                query_param(&query, "uploadId"),
                query_param(&query, "partNumber").and_then(|s| s.parse::<u32>().ok()),
            ) {
                let Some(up) = guard.uploads.get_mut(&up_id) else {
                    return s3_resp(StatusCode::NOT_FOUND, vec![], Vec::new());
                };
                let petag = format!("\"{}\"", sha256_hex(&body));
                up.parts.insert(pnum, body.to_vec());
                return s3_resp(StatusCode::OK, vec![("etag", petag)], Vec::new());
            }
            if hdr("if-none-match").as_deref() == Some("*") && guard.objects.contains_key(&key) {
                return s3_resp(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
            }
            if let Some(exp) = hdr("if-match") {
                let norm = |s: &str| s.trim().trim_matches('"').to_string();
                let ok = guard
                    .objects
                    .get(&key)
                    .is_some_and(|o| norm(&o.etag) == norm(&exp));
                if !ok {
                    return s3_resp(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
                }
            }
            let etag = format!("\"{}\"", sha256_hex(&body));
            let csum = hdr("x-amz-checksum-sha256").unwrap_or_else(|| b64_sha256(&body));
            guard.objects.insert(
                key,
                MockObj {
                    bytes: body.to_vec(),
                    etag: etag.clone(),
                    meta_sha256: hdr("x-amz-meta-sha256"),
                    checksum_sha256: csum,
                },
            );
            s3_resp(StatusCode::OK, vec![("etag", etag)], Vec::new())
        }
        Method::HEAD => {
            let Some(obj) = guard.objects.get(&key) else {
                return s3_resp(StatusCode::NOT_FOUND, vec![], Vec::new());
            };
            let mut hdrs = vec![
                ("etag", obj.etag.clone()),
                ("content-length", obj.bytes.len().to_string()),
                ("x-amz-checksum-type", "FULL_OBJECT".into()),
                ("x-amz-checksum-sha256", obj.checksum_sha256.clone()),
            ];
            if let Some(ref m) = obj.meta_sha256 {
                hdrs.push(("x-amz-meta-sha256", m.clone()));
            }
            s3_resp(StatusCode::OK, hdrs, Vec::new())
        }
        Method::GET => {
            let Some(obj) = guard.objects.get(&key) else {
                return s3_resp(StatusCode::NOT_FOUND, vec![], Vec::new());
            };
            if let Some(spec) =
                hdr("range").and_then(|r| r.strip_prefix("bytes=").map(ToOwned::to_owned))
            {
                let (s_str, e_str) = spec.split_once('-').unwrap_or((&spec, ""));
                let start = s_str.parse::<usize>().unwrap_or(0);
                if start >= obj.bytes.len() {
                    return s3_resp(StatusCode::OK, vec![("etag", obj.etag.clone())], Vec::new());
                }
                let end = if e_str.is_empty() {
                    obj.bytes.len() - 1
                } else {
                    e_str
                        .parse::<usize>()
                        .unwrap_or(obj.bytes.len() - 1)
                        .min(obj.bytes.len() - 1)
                };
                return s3_resp(
                    StatusCode::PARTIAL_CONTENT,
                    vec![("etag", obj.etag.clone())],
                    obj.bytes[start..=end].to_vec(),
                );
            }
            s3_resp(
                StatusCode::OK,
                vec![("etag", obj.etag.clone())],
                obj.bytes.clone(),
            )
        }
        Method::DELETE => {
            if let Some(up_id) = query_param(&query, "uploadId") {
                guard.uploads.remove(&up_id);
            } else {
                guard.objects.remove(&key);
            }
            s3_resp(StatusCode::NO_CONTENT, vec![], Vec::new())
        }
        _ => s3_resp(StatusCode::METHOD_NOT_ALLOWED, vec![], Vec::new()),
    }
}

async fn spawn_mock_s3() -> (String, Arc<Mutex<MockS3State>>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(Mutex::new(MockS3State::default()));
    let app = Router::new()
        .route("/:bucket", any(mock_s3_bucket))
        .route("/:bucket/*key", any(mock_s3_object))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = deepseek_gateway::axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state, handle)
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn write_target_record(root: &Path, target_id: &str, prefix: &str, s3_endpoint: &str) {
    let dir = root.join(".backup-targets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{target_id}.json")),
        serde_json::to_vec_pretty(&json!({
            "targetId": target_id,
            "kind": "s3",
            "bucket": "fed-bucket",
            "prefix": prefix,
            "endpointUrl": s3_endpoint,
            "region": "us-east-1",
            "failureDomain": format!("az-{prefix}"),
            "quotaBytes": 100_000_000_i64,
        }))
        .unwrap(),
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_node_files(
    dir: &Path,
    fleet_id: &str,
    _peer_fleet_id: &str,
    identity: &Value,
    signer_bundle: &Value,
    peer_identity: &Value,
    peer_metadata: &Value,
    target_id: &str,
    custody: Value,
    fd_meta: Value,
    now_ts: i64,
) -> PathBuf {
    let node_dir = dir.join(format!("node-{fleet_id}"));
    std::fs::create_dir_all(&node_dir).unwrap();
    let id_path = node_dir.join("identity.json");
    let signer_path = node_dir.join("signer.bundle.json");
    let peer_reg_path = node_dir.join("peer_trust.sqlite3");
    let cfg_path = node_dir.join("node.config.json");

    std::fs::write(&id_path, serde_json::to_vec_pretty(identity).unwrap()).unwrap();
    std::fs::write(
        &signer_path,
        serde_json::to_vec_pretty(signer_bundle).unwrap(),
    )
    .unwrap();

    let peer_reg = PeerTrustRegistry::open(&peer_reg_path, identity.clone()).unwrap();
    peer_reg
        .pin_peer_identity(
            peer_identity,
            peer_metadata,
            "test-ceremony",
            "mutual-pin",
            true,
            now_ts,
        )
        .unwrap();

    std::fs::write(
        &cfg_path,
        serde_json::to_vec_pretty(&json!({
            "schema": NODE_CONFIG_SCHEMA,
            "fleetId": fleet_id,
            "publicIdentityPath": "identity.json",
            "signerBundlePath": "signer.bundle.json",
            "peerRegistryPath": "peer_trust.sqlite3",
            "transferJournalPath": "transfer_journal.sqlite3",
            "receiverDbPath": "receiver.sqlite3",
            "stagingDir": "staging",
            "durabilityDbPath": "durability.sqlite3",
            "custodyDbPath": "custody.sqlite3",
            "nodeStateDbPath": "node_state.sqlite3",
            "remoteTargetId": target_id,
            "failureDomainMetadata": fd_meta,
            "readiness": {
                "wireCompatibility": ["object-set-v1", "receipt-v4", "commit-v4", "fastcdc-v3"],
                "availableFailureDomains": ["az-1"],
                "forecastHeadroom": 1000,
                "costClass": "standard",
                "readiness": "READY",
            },
            "maxIngressBytes": 128 * 1024 * 1024,
            "ownerInstanceId": format!("inst-{fleet_id}"),
            "custody": custody,
        }))
        .unwrap(),
    )
    .unwrap();
    cfg_path
}

fn fed_bin() -> &'static str {
    env!("CARGO_BIN_EXE_deepseek-federation-node")
}

#[test]
fn cli_and_startup_validation_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("missing.json");

    let run = |args: &[&str], op_tok: &str, signer_pw: Option<&str>, stdin_data: Option<&str>| {
        let mut cmd = Command::new(fed_bin());
        cmd.args(args)
            .env("DEEPSEEK_FEDERATION_OPERATOR_TOKEN", op_tok);
        if let Some(pw) = signer_pw {
            cmd.env("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE", pw);
        } else {
            cmd.env_remove("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE");
        }
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(s) = stdin_data {
            if let Some(mut sin) = child.stdin.take() {
                let _ = sin.write_all(s.as_bytes());
            }
        }
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        (out.status.success(), err)
    };

    let (ok, err) = run(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--host",
            "0.0.0.0",
            "--port",
            "8448",
        ],
        OP_TOKEN_A,
        Some(SIGNER_PASS),
        None,
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_NODE_NON_LOOPBACK_REQUIRES_OPT_IN");

    let (ok, err) = run(
        &["--config", cfg.to_str().unwrap(), "--port", "0"],
        OP_TOKEN_A,
        Some(SIGNER_PASS),
        None,
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_NODE_PORT_INVALID");

    let (ok, err) = run(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--port",
            "8448",
            "--ssl-certfile",
            tmp.path().join("c.pem").to_str().unwrap(),
        ],
        OP_TOKEN_A,
        Some(SIGNER_PASS),
        None,
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_NODE_TLS_CONFIG_INVALID");

    let (ok, err) = run(
        &["--config", cfg.to_str().unwrap(), "--port", "8448"],
        "short",
        Some(SIGNER_PASS),
        None,
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_OPERATOR_TOKEN_INVALID");

    let (ok, err) = run(
        &["--config", cfg.to_str().unwrap(), "--port", "8448"],
        OP_TOKEN_A,
        None,
        None,
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_SIGNER_PASSPHRASE_REQUIRED");

    let (ok, err) = run(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--port",
            "8448",
            "--recovery-identity-stdin",
        ],
        OP_TOKEN_A,
        Some(SIGNER_PASS),
        Some("\n"),
    );
    assert!(!ok);
    assert_eq!(err, "FEDERATION_RECOVERY_IDENTITY_BINDING_REQUIRED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_operator_guards_and_component_checks_fail_closed() {
    let (_s3_ep, _s3_state, _s3_handle) = spawn_mock_s3().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = EnvGuard::set(&[
        ("DEEPSEEK_INFRA_ROOT", root.to_string_lossy().into_owned()),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("AWS_ACCESS_KEY_ID", "test-ak".to_string()),
        ("AWS_SECRET_ACCESS_KEY", "test-sk".to_string()),
    ]);
    write_target_record(root, "s3-a", "a", &_s3_ep);

    let now = Utc::now();
    let now_ts = now.timestamp();
    let nb = (now - ChronoDuration::seconds(10))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let exp = (now + ChronoDuration::hours(2))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let (id_a, bundle_a) =
        create_fleet_signer_material("fleet-a", SIGNER_PASS.as_bytes(), 1, &nb, &exp).unwrap();
    let (id_b, _bundle_b) =
        create_fleet_signer_material("fleet-b", SIGNER_PASS.as_bytes(), 1, &nb, &exp).unwrap();
    let meta_b =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-b", "siteClass": "region"});
    let meta_a =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-a", "siteClass": "region"});

    let cfg_path = build_node_files(
        root,
        "fleet-a",
        "fleet-b",
        &id_a,
        &bundle_a,
        &id_b,
        &meta_b,
        "s3-a",
        json!({"peerFleetId": "fleet-b", "mode": "COLD_CUSTODY", "actor": "test"}),
        meta_a,
        now_ts,
    );
    let node = load_federation_node(&cfg_path, SIGNER_PASS.as_bytes(), None).unwrap();
    let router = create_federation_router(node, OP_TOKEN_A).unwrap();

    // Missing ConnectInfo fails closed with 403 loopback required.
    let req_no_client = Request::builder()
        .method("POST")
        .uri("/federation/v1/operator/challenges")
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, "30")
        .body(Body::from(r#"{"destinationFleetId":"fleet-b"}"#))
        .unwrap();
    let resp = router.clone().oneshot(req_no_client).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(
        &deepseek_gateway::axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["code"], "FEDERATION_OPERATOR_LOOPBACK_REQUIRED");

    // Non-loopback ConnectInfo fails closed with 403.
    let mut req_remote = Request::builder()
        .method("POST")
        .uri("/federation/v1/operator/challenges")
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, "30")
        .body(Body::from(r#"{"destinationFleetId":"fleet-b"}"#))
        .unwrap();
    req_remote
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            4444,
        )));
    let resp = router.clone().oneshot(req_remote).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Loopback + wrong token fails closed with 401.
    let mut req_bad_tok = Request::builder()
        .method("POST")
        .uri("/federation/v1/operator/challenges")
        .header(OPERATOR_TOKEN_HEADER, "wrong-token-value-xx")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, "30")
        .body(Body::from(r#"{"destinationFleetId":"fleet-b"}"#))
        .unwrap();
    req_bad_tok
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            5555,
        )));
    let resp = router.clone().oneshot(req_bad_tok).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(
        &deepseek_gateway::axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["code"], "FEDERATION_OPERATOR_AUTH_REQUIRED");
    const _: () = assert!(MAX_FEDERATION_COMPONENT_BYTES == 512 * 1024 * 1024);
}

struct TmpView<'a>(&'a Path);

impl TmpView<'_> {
    fn path(&self) -> &Path {
        self.0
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_fleet_end_to_end_http_and_tls_federation_and_dr_drill() {
    run_two_fleet_ceremony(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_fleet_inprocess_http_tls_and_error_matrix() {
    run_two_fleet_ceremony(true).await;
}

async fn run_two_fleet_ceremony(in_process: bool) {
    let (s3_ep, s3_state, _s3_handle) = spawn_mock_s3().await;
    let shared_tmp = tempfile::tempdir().unwrap();
    let sep_tmp_a = tempfile::tempdir().unwrap();
    let sep_tmp_b = tempfile::tempdir().unwrap();
    let tmp_a = TmpView(if in_process {
        shared_tmp.path()
    } else {
        sep_tmp_a.path()
    });
    let tmp_b = TmpView(if in_process {
        shared_tmp.path()
    } else {
        sep_tmp_b.path()
    });
    let static_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(static_dir.path().join("ui")).unwrap();
    std::fs::write(static_dir.path().join("ui/index.html"), "<!doctype html>").unwrap();

    let (recovery_secret, recovery_recipient) = ephemeral_identity();

    // 1. Seed Fleet A workspace & create a genuine encrypted object-set-v1 backup on S3.
    let source_receipt: Value = {
        let root_a = tmp_a.path();
        std::fs::write(root_a.join(".auth-token"), GW_TOKEN).unwrap();
        let _env = EnvGuard::set(&[
            ("DEEPSEEK_INFRA_ROOT", root_a.to_string_lossy().into_owned()),
            ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
            ("AUTH_TOKEN", GW_TOKEN.to_string()),
            ("AUTH_DISABLED", String::new()),
            ("GO_CONTROL_ADDR", String::new()),
            ("DEEPSEEK_GO_CONTROL_URL", String::new()),
            ("AWS_ACCESS_KEY_ID", "test-ak".to_string()),
            ("AWS_SECRET_ACCESS_KEY", "test-sk".to_string()),
        ]);
        std::fs::create_dir_all(root_a.join(".projects/proj-fed")).unwrap();
        std::fs::write(
            root_a.join(".projects/proj-fed/project.json"),
            r#"{"id":"proj-fed","name":"Fed Test"}"#,
        )
        .unwrap();
        std::fs::write(
            root_a.join(".projects/proj-fed/plan.txt"),
            "sovereign two-fleet disaster recovery payload\n",
        )
        .unwrap();
        std::fs::create_dir_all(root_a.join(".memory")).unwrap();
        std::fs::write(root_a.join(".memory/memories.json"), r#"{"items":[]}"#).unwrap();

        write_target_record(root_a, "s3-a", "pref-a", &s3_ep);
        let ret_dir = root_a.join(".backup-retention");
        std::fs::create_dir_all(&ret_dir).unwrap();
        std::fs::write(
            ret_dir.join("ret_a.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "retentionPolicyId": "ret_a",
                "keepLast": 2,
                "keepHourly": 0,
                "keepDaily": 0,
                "keepWeekly": 0,
                "keepMonthly": 0,
                "trashGraceHours": 24,
                "minimumHealthyCopies": 1,
                "protectPinned": true,
            }))
            .unwrap(),
        )
        .unwrap();
        let pol_dir = root_a.join(".backup-policies");
        std::fs::create_dir_all(&pol_dir).unwrap();
        std::fs::write(
            pol_dir.join("pol_a.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "policyId": "pol_a",
                "name": "Fed Policy A",
                "enabled": true,
                "targetId": "s3-a",
                "primaryTargetId": "s3-a",
                "retentionPolicyId": "ret_a",
                "schedule": {"cron": "0 3 * * *", "timezone": "UTC"},
                "scope": {"mode": "full", "coveragePolicy": "best-effort", "includeExternalState": false},
                "frontendMirror": {"mode": "best-effort"},
                "protection": {"mode": "age-recipient", "recipients": [recovery_recipient]},
                "retry": {"maxAttempts": 2, "initialBackoffSeconds": 30, "maxBackoffSeconds": 60},
            }))
            .unwrap(),
        )
        .unwrap();

        let gw = create_production_app(static_dir.path()).unwrap();
        let run_req = Request::builder()
            .method("POST")
            .uri("/api/workspace/backup-policies/pol_a/run")
            .header(header::HOST, "127.0.0.1:8080")
            .header(header::AUTHORIZATION, format!("Bearer {GW_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "2")
            .body(Body::from("{}"))
            .unwrap();
        let resp = gw.oneshot(run_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let run_body: Value = serde_json::from_slice(
            &deepseek_gateway::axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let backup_id = run_body["backupId"].as_str().unwrap();
        let key = format!("pref-a/receipts/{backup_id}.json");
        let guard = s3_state.lock().unwrap();
        let rbytes = guard.objects.get(&key).unwrap().bytes.clone();
        serde_json::from_slice(&rbytes).unwrap()
    };

    // 2. Setup Fleet B target & mutual identities + online signers.
    write_target_record(tmp_b.path(), "s3-b", "pref-b", &s3_ep);
    let now = Utc::now();
    let now_ts = now.timestamp();
    let nb = (now - ChronoDuration::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let exp = (now + ChronoDuration::hours(2))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let (id_a, bundle_a) =
        create_fleet_signer_material("fleet-a", SIGNER_PASS.as_bytes(), 1, &nb, &exp).unwrap();
    let (id_b, bundle_b) =
        create_fleet_signer_material("fleet-b", SIGNER_PASS.as_bytes(), 1, &nb, &exp).unwrap();
    let meta_a =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-a", "siteClass": "region"});
    let meta_b =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-b", "siteClass": "region"});

    let cfg_a = build_node_files(
        tmp_a.path(),
        "fleet-a",
        "fleet-b",
        &id_a,
        &bundle_a,
        &id_b,
        &meta_b,
        "s3-a",
        json!({"peerFleetId": "fleet-b", "mode": "COLD_CUSTODY", "actor": "test"}),
        meta_a.clone(),
        now_ts,
    );
    let cfg_b = build_node_files(
        tmp_b.path(),
        "fleet-b",
        "fleet-a",
        &id_b,
        &bundle_b,
        &id_a,
        &meta_a,
        "s3-b",
        json!({
            "peerFleetId": "fleet-a",
            "mode": "RECOVERY_CAPABLE",
            "actor": "test",
            "ageRecipient": recovery_recipient,
        }),
        meta_b.clone(),
        now_ts,
    );

    // Accept mutual online signer certs in each peer trust registry.
    let reg_a = PeerTrustRegistry::open(
        &tmp_a.path().join("node-fleet-a/peer_trust.sqlite3"),
        id_a.clone(),
    )
    .unwrap();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b["certificate"], "test-ceremony", now_ts)
        .unwrap();
    let reg_b = PeerTrustRegistry::open(
        &tmp_b.path().join("node-fleet-b/peer_trust.sqlite3"),
        id_b.clone(),
    )
    .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a["certificate"], "test-ceremony", now_ts)
        .unwrap();

    // 3. Generate self-signed TLS cert for Fleet B HTTPS and spawn both real binaries.
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let cert_pem = cert.pem();
    let cert_path = tmp_b.path().join("node-fleet-b/tls-cert.pem");
    let key_path = tmp_b.path().join("node-fleet-b/tls-key.pem");
    std::fs::write(&cert_path, &cert_pem).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();

    let mut _inproc_env: Option<EnvGuard> = None;
    let mut _guard_a: Option<ChildGuard> = None;
    let mut _guard_b: Option<ChildGuard> = None;
    let mut _task_a: Option<TaskAbortGuard> = None;
    let mut _task_b: Option<TaskAbortGuard> = None;
    let mut inproc_router_a: Option<Router> = None;

    let (port_a, port_b) = if in_process {
        _inproc_env = Some(EnvGuard::set(&[
            (
                "DEEPSEEK_INFRA_ROOT",
                shared_tmp.path().to_string_lossy().into_owned(),
            ),
            ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
            ("AWS_ACCESS_KEY_ID", "test-ak".to_string()),
            ("AWS_SECRET_ACCESS_KEY", "test-sk".to_string()),
        ]));

        let node_a = load_federation_node(&cfg_a, SIGNER_PASS.as_bytes(), None).unwrap();
        assert_eq!(
            create_federation_router(
                load_federation_node(&cfg_a, SIGNER_PASS.as_bytes(), None).unwrap(),
                "short"
            )
            .unwrap_err()
            .code,
            "FEDERATION_OPERATOR_TOKEN_INVALID"
        );
        let router_a = create_federation_router(node_a, OP_TOKEN_A).unwrap();
        inproc_router_a = Some(router_a.clone());

        let rec_id = Zeroizing::new(recovery_secret.clone().into_bytes());
        let node_b = load_federation_node(&cfg_b, SIGNER_PASS.as_bytes(), Some(&rec_id)).unwrap();
        let router_b = create_federation_router(node_b, OP_TOKEN_B).unwrap();
        let tls_b = load_tls_acceptor(&cert_path, &key_path).unwrap();

        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pa = listener_a.local_addr().unwrap().port();
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pb = listener_b.local_addr().unwrap().port();

        _task_a = Some(TaskAbortGuard(Some(tokio::spawn(async move {
            let _ = serve_federation_listener(listener_a, router_a, None).await;
        }))));
        _task_b = Some(TaskAbortGuard(Some(tokio::spawn(async move {
            let _ = serve_federation_listener(listener_b, router_b, Some(tls_b)).await;
        }))));
        (pa, pb)
    } else {
        let pa = free_loopback_port();
        let pb = free_loopback_port();

        let child_a = Command::new(fed_bin())
            .args([
                "--config",
                cfg_a.to_str().unwrap(),
                "--port",
                &pa.to_string(),
            ])
            .env("DEEPSEEK_INFRA_ROOT", tmp_a.path())
            .env("DEEPSEEK_RUNTIME_MODE", "python_disabled")
            .env("DEEPSEEK_FEDERATION_OPERATOR_TOKEN", OP_TOKEN_A)
            .env("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE", SIGNER_PASS)
            .env("AWS_ACCESS_KEY_ID", "test-ak")
            .env("AWS_SECRET_ACCESS_KEY", "test-sk")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        _guard_a = Some(ChildGuard(Some(child_a)));

        let mut cmd_b = Command::new(fed_bin());
        cmd_b
            .args([
                "--config",
                cfg_b.to_str().unwrap(),
                "--host",
                "127.0.0.1",
                "--port",
                &pb.to_string(),
                "--allow-non-loopback",
                "--ssl-certfile",
                cert_path.to_str().unwrap(),
                "--ssl-keyfile",
                key_path.to_str().unwrap(),
                "--recovery-identity-stdin",
            ])
            .env("DEEPSEEK_INFRA_ROOT", tmp_b.path())
            .env("DEEPSEEK_RUNTIME_MODE", "python_disabled")
            .env("DEEPSEEK_FEDERATION_OPERATOR_TOKEN", OP_TOKEN_B)
            .env("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE", SIGNER_PASS)
            .env("AWS_ACCESS_KEY_ID", "test-ak")
            .env("AWS_SECRET_ACCESS_KEY", "test-sk")
            .stdin(Stdio::piped());
        let mut child_b = cmd_b.spawn().unwrap();
        {
            let mut sin = child_b.stdin.take().unwrap();
            sin.write_all(recovery_secret.as_bytes()).unwrap();
            sin.write_all(b"\n").unwrap();
        }
        _guard_b = Some(ChildGuard(Some(child_b)));
        (pa, pb)
    };

    let base_a = format!("http://127.0.0.1:{port_a}");
    let base_b = format!("https://127.0.0.1:{port_b}");
    let client = reqwest::Client::builder()
        .add_root_certificate(Certificate::from_pem(cert_pem.as_bytes()).unwrap())
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    // Wait for both health endpoints.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let a_ok = client
            .get(format!("{base_a}/federation/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        let b_ok = client
            .get(format!("{base_b}/federation/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if a_ok && b_ok {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "federation nodes failed to become healthy"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 4. Readiness exchange (B -> A verified)
    let r = client
        .post(format!("{base_b}/federation/v1/peer/readiness"))
        .header(header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let b_readiness: Value = json_manual_parse(r).await;
    let resp = client
        .post(format!("{base_a}/federation/v1/operator/readiness/verify"))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(
                &json!({"expectedPeerFleetId": "fleet-b", "attestation": b_readiness}),
            )
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. Bilateral signed challenge (A issues -> B responds -> A verifies).
    let r = client
        .post(format!("{base_a}/federation/v1/operator/challenges"))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(
                &json!({"destinationFleetId": "fleet-b", "sessionPurpose": "REMOTE_CUSTODY"}),
            )
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let ch: Value = json_manual_parse(r).await;
    let r = client
        .post(format!("{base_b}/federation/v1/peer/challenges/respond"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"challenge": ch})).unwrap())
        .send()
        .await
        .unwrap();
    let ch_resp: Value = json_manual_parse(r).await;
    let sess_resp = client
        .post(format!("{base_a}/federation/v1/operator/challenges/verify"))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"challenge": ch, "response": ch_resp})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::OK);

    // 6. Propose transfer on Fleet A.
    let r = client
        .post(format!("{base_a}/federation/v1/operator/transfers"))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(
                &json!({"destinationFleetId": "fleet-b", "sourceReceipt": source_receipt}),
            )
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let prop_resp: Value = json_manual_parse(r).await;
    let transfer_id = prop_resp["transfer"]["transferId"]
        .as_str()
        .unwrap()
        .to_string();
    let policy_id = prop_resp["transfer"]["policyId"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_id = prop_resp["transfer"]["backupId"]
        .as_str()
        .unwrap()
        .to_string();
    let obj_digest = prop_resp["objectSetDigest"].as_str().unwrap().to_string();
    let total_bytes = source_receipt["size"].as_u64().unwrap();

    // 7. Issue & verify ingress grant.
    let r = client
        .post(format!("{base_b}/federation/v1/peer/ingress-grants"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&json!({
                "sourceFleetId": "fleet-a",
                "sessionNonce": ch["nonce"],
                "transferId": transfer_id,
                "policyId": policy_id,
                "backupId": backup_id,
                "objectSetDigest": obj_digest,
                "totalBytes": total_bytes,
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let grant: Value = json_manual_parse(r).await;
    let grant_id = grant["grantId"].as_str().unwrap().to_string();
    let vg_resp = client
        .post(format!(
            "{base_a}/federation/v1/operator/ingress-grants/verify"
        ))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"grant": grant})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(vg_resp.status(), StatusCode::OK);

    // 8. Declare replica on Fleet B & stream every object-set-v1 ciphertext component over HTTPS.
    let decl_resp = client
        .post(format!(
            "{base_b}/federation/v1/peer/transfers/{transfer_id}/declaration"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&json!({"grantId": grant_id, "sourceReceipt": source_receipt}))
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(decl_resp.status(), StatusCode::OK);

    let objects = source_receipt["objects"].as_array().unwrap();
    // Negative check: length mismatch fails closed with 409 FEDERATION_COMPONENT_LENGTH_MISMATCH
    let first_digest = objects[0]["digest"].as_str().unwrap();
    let bad_put = client
        .put(format!(
            "{base_b}/federation/v1/peer/transfers/{transfer_id}/components/{first_digest}?grantId={grant_id}&writeId=w-bad"
        ))
        .body(vec![0u8; 1])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_put.status(), StatusCode::CONFLICT);
    let bad_body = json_manual_parse(bad_put).await;
    assert_eq!(bad_body["code"], "FEDERATION_COMPONENT_LENGTH_MISMATCH");

    for (idx, item) in objects.iter().enumerate() {
        let dig = item["digest"].as_str().unwrap();
        let s3_key = format!("pref-a/objects/sha256/{}/{dig}.age", &dig[..2]);
        let cipher_bytes = s3_state
            .lock()
            .unwrap()
            .objects
            .get(&s3_key)
            .unwrap()
            .bytes
            .clone();
        let put_resp = client
            .put(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}/components/{dig}?grantId={grant_id}&writeId=w-{idx}"
            ))
            .body(cipher_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
    }

    // 9. Reconcile & mark remote verifying.
    let rec_resp = client
        .get(format!(
            "{base_b}/federation/v1/peer/transfers/{transfer_id}?grantId={grant_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(rec_resp.status(), StatusCode::OK);
    let mv_resp = client
        .post(format!(
            "{base_a}/federation/v1/operator/transfers/{transfer_id}/remote-verifying"
        ))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"grantId": grant_id, "remoteTargetId": "s3-b"})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(mv_resp.status(), StatusCode::OK);

    // 10. Commit replica on Fleet B (+ idempotency check).
    let r = client
        .post(format!(
            "{base_b}/federation/v1/peer/transfers/{transfer_id}/commit"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"grantId": grant_id})).unwrap())
        .send()
        .await
        .unwrap();
    let commit_1: Value = json_manual_parse(r).await;
    assert_eq!(commit_1["effectType"], "FEDERATED_REPLICA_COMMIT");
    assert_eq!(commit_1["converged"], true);
    let r = client
        .post(format!(
            "{base_b}/federation/v1/peer/transfers/{transfer_id}/commit"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"grantId": grant_id})).unwrap())
        .send()
        .await
        .unwrap();
    let commit_2: Value = json_manual_parse(r).await;
    assert_eq!(commit_1, commit_2);

    // 11. Verify replica attestation on Fleet A.
    let r = client
        .post(format!(
            "{base_a}/federation/v1/operator/transfers/{transfer_id}/replica-attestations/verify"
        ))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&json!({
                "attestation": commit_1["attestation"],
                "remoteReceiptBase64": commit_1["remoteReceiptBase64"],
                "remoteCommitBase64": commit_1["remoteCommitBase64"],
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let rep_ver: Value = json_manual_parse(r).await;
    assert_eq!(rep_ver["transfer"]["state"], "SUCCEEDED");
    assert_eq!(rep_ver["federatedCopy"]["localDurabilityCredit"], false);
    assert_eq!(rep_ver["federatedCopy"]["status"], "FEDERATED_COMMITTED");

    // 12. Execute real recovery-capable DR drill on Fleet B & verify DR attestation on Fleet A.
    let drill_resp = client
        .post(format!(
            "{base_b}/federation/v1/operator/transfers/{transfer_id}/dr-drills"
        ))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_B)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"requestId": "dr-req-480-1"})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(drill_resp.status(), StatusCode::OK);
    let drill_body = json_manual_parse(drill_resp).await;
    assert_eq!(drill_body["effectType"], "FEDERATED_DR_DRILL");
    assert_eq!(drill_body["productionRestoreResult"]["result"], "success");
    assert_eq!(
        drill_body["productionRestoreResult"]["cleanupCompleted"],
        true
    );

    let dr_ver = client
        .post(format!(
            "{base_a}/federation/v1/operator/transfers/{transfer_id}/dr-attestations/verify"
        ))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"attestation": drill_body["attestation"]})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(dr_ver.status(), StatusCode::OK);
    let _ = FEDERATED_DURABILITY_STATUS_SCHEMA;

    if let Some(router_a) = inproc_router_a {
        // TLS config error branches
        assert!(load_tls_acceptor(&tmp_b.path().join("missing.pem"), &key_path).is_err());
        let bad_cert = tmp_b.path().join("bad-cert.pem");
        let bad_key = tmp_b.path().join("bad-key.pem");
        std::fs::write(&bad_cert, b"not-a-cert").unwrap();
        std::fs::write(&bad_key, b"not-a-key").unwrap();
        assert!(load_tls_acceptor(&bad_cert, &key_path).is_err());
        assert!(load_tls_acceptor(&cert_path, &bad_key).is_err());

        // Non-loopback IPv4 -> 403, IPv6 ::1 and ::ffff:127.0.0.1 -> allowed
        let mut req_remote = Request::builder()
            .method("POST")
            .uri("/federation/v1/operator/challenges")
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"destinationFleetId":"fleet-b","sessionPurpose":"REMOTE_CUSTODY"}"#,
            ))
            .unwrap();
        req_remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                44321,
            )));
        let resp_remote = router_a.clone().oneshot(req_remote).await.unwrap();
        assert_eq!(resp_remote.status(), StatusCode::FORBIDDEN);

        for loopback_ip in [
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            "::ffff:127.0.0.1".parse::<IpAddr>().unwrap(),
        ] {
            let mut req_v6 = Request::builder()
                .method("POST")
                .uri("/federation/v1/operator/challenges")
                .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"destinationFleetId":"fleet-b","sessionPurpose":"REMOTE_CUSTODY"}"#,
                ))
                .unwrap();
            req_v6
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(loopback_ip, 50000)));
            let resp_v6 = router_a.clone().oneshot(req_v6).await.unwrap();
            assert_eq!(resp_v6.status(), StatusCode::OK);
        }

        // JSON/Content-Length validation errors on peer endpoint
        for (hdrs, body) in [
            (vec![(header::CONTENT_LENGTH, "notanumber")], b"{}".to_vec()),
            (vec![(header::CONTENT_LENGTH, "0")], b"{}".to_vec()),
            (vec![(header::CONTENT_LENGTH, "8388609")], b"{}".to_vec()),
            (vec![], Vec::new()),
            (vec![], b"not-json".to_vec()),
            (vec![], b"[1,2,3]".to_vec()),
        ] {
            let mut bld = Request::builder()
                .method("POST")
                .uri("/federation/v1/peer/readiness")
                .header(header::CONTENT_TYPE, "application/json");
            for (k, v) in hdrs {
                bld = bld.header(k, v);
            }
            let r = router_a
                .clone()
                .oneshot(bld.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert!(
                r.status().is_client_error(),
                "expected 4xx, got {}",
                r.status()
            );
        }

        // Query / Content-Length errors on component upload and transfer status
        let r_bad_comp = router_a
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/federation/v1/peer/transfers/tx-unknown/components/sha256:00?grantId=bad&writeId=w1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(r_bad_comp.status().is_client_error());

        let r_status_missing = router_a
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/federation/v1/peer/transfers/tx-unknown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(r_status_missing.status().is_client_error());

        // Exercise remaining error routes on invalid IDs/payloads
        for (uri, op) in [
            ("/federation/v1/peer/challenges/respond", false),
            ("/federation/v1/peer/ingress-grants", false),
            ("/federation/v1/peer/transfers/tx-x/declaration", false),
            ("/federation/v1/peer/transfers/tx-x/commit", false),
            ("/federation/v1/operator/readiness/verify", true),
            ("/federation/v1/operator/challenges/verify", true),
            ("/federation/v1/operator/transfers", true),
            ("/federation/v1/operator/ingress-grants/verify", true),
            (
                "/federation/v1/operator/transfers/tx-x/remote-verifying",
                true,
            ),
            (
                "/federation/v1/operator/transfers/tx-x/replica-attestations/verify",
                true,
            ),
            ("/federation/v1/operator/transfers/tx-x/dr-drills", true),
            (
                "/federation/v1/operator/transfers/tx-x/dr-attestations/verify",
                true,
            ),
        ] {
            let mut bld = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json");
            if op {
                bld = bld.header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A);
            }
            let mut req = bld.body(Body::from("{}")).unwrap();
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                50001,
            )));
            let r = router_a.clone().oneshot(req).await.unwrap();
            assert!(
                r.status().is_client_error(),
                "expected 4xx on {uri}, got {}",
                r.status()
            );
        }
    }
}

async fn json_manual_parse(resp: reqwest::Response) -> Value {
    let raw = resp.bytes().await.unwrap();
    serde_json::from_slice(&raw).unwrap_or_else(|e| {
        panic!(
            "invalid json response ({e}): {}",
            String::from_utf8_lossy(&raw)
        )
    })
}

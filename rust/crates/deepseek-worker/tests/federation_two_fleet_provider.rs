//! Real two-fleet / four-MinIO native federation recovery, SIGKILL failover,
//! signer credential rotation/revocation, and cryptographic proof verification.
//!
//! Covers:
//! - Fleet A (MinIO A, B with Fleet A credentials) -> Fleet B (MinIO D, E with
//!   distinct `FEDERATION_MINIO_ROOT_USER`/`PASSWORD` credentials).
//! - Real encrypted `object-set-v1` backup produced by `deepseek-gateway` and
//!   streamed over TLS between spawned `deepseek-federation-node` processes.
//! - Mid-transfer receiver SIGKILL -> restart -> `GET /peer/transfers/{id}`
//!   reconciliation -> same-`writeId` component replay -> commit -> post-commit
//!   receiver SIGKILL -> idempotent commit replay -> direct S3 byte & SHA-256 check.
//! - Sender SIGKILL -> restart -> replica attestation verify -> real recovery-capable
//!   DR drill -> DR attestation verify -> direct `verify_federation_document` checks.
//! - Ed25519 online signer rotation (`seq 1` -> `seq 2`), revocation of `seq 1`,
//!   fail-closed `FEDERATION_SIGNER_REVOKED`, and full rotated transfer MinIO B -> E.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deepseek_federation::{
    PURPOSE_DR_ATTESTATION, PURPOSE_REPLICA_ATTESTATION, REPLICA_ATTESTATION_SCHEMA,
    create_fleet_root_and_signer_material, verify_federation_document,
};
use deepseek_gateway::axum::body::{Body, to_bytes};
use deepseek_gateway::axum::http::{Request as HttpRequest, StatusCode, header};
use deepseek_gateway::create_production_app;
use deepseek_gateway::reqwest::{self, Certificate};
use deepseek_gateway::tower::ServiceExt as _;
use deepseek_policy::backup_retention::chrono::{Duration as ChronoDuration, Utc};
use deepseek_policy::backup_unlock::ephemeral_identity;
use deepseek_storage::target_s3::{ResolvedCredentials, TargetS3Store};
use deepseek_worker::federation_node::NODE_CONFIG_SCHEMA;
use deepseek_worker::federation_node::custody_dr::DR_DRILL_ATTESTATION_SCHEMA;
use deepseek_worker::federation_node::http::OPERATOR_TOKEN_HEADER;
use deepseek_worker::federation_node::trust::PeerTrustRegistry;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const GW_TOKEN: &str = "federation-provider-gw-token-480";
const OP_TOKEN_A: &str = "operator-token-fleet-a-provider-480";
const OP_TOKEN_B: &str = "operator-token-fleet-b-provider-480";
const SIGNER_PASS: &str = "federation-provider-passphrase-480";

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

impl ChildGuard {
    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

#[derive(Clone)]
struct S3Creds {
    access_key: String,
    secret_key: String,
}

impl S3Creds {
    fn to_resolved(&self) -> ResolvedCredentials {
        ResolvedCredentials {
            access_key: self.access_key.clone(),
            secret_key: self.secret_key.clone(),
            session_token: None,
        }
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn fed_bin() -> String {
    match std::env::var("DEEPSEEK_TEST_FEDERATION_NODE_BINARY") {
        Ok(val) if !val.trim().is_empty() => val,
        _ => env!("CARGO_BIN_EXE_deepseek-federation-node").to_string(),
    }
}

fn minio_federation_configured() -> bool {
    let configured = std::env::var("DEEPSEEK_NATIVE_FED_FLEET_A_ENDPOINTS")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
        && std::env::var("DEEPSEEK_NATIVE_FED_FLEET_B_ENDPOINTS")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
    assert!(
        configured || std::env::var("DEEPSEEK_REQUIRE_REAL_S3_TESTS").as_deref() != Ok("1"),
        "required two-fleet MinIO endpoints are missing"
    );
    configured
}

fn split_two_endpoints(env_name: &str) -> [String; 2] {
    let raw = std::env::var(env_name).unwrap_or_else(|_| panic!("{env_name} must be set"));
    let parts: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(
        parts.len(),
        2,
        "{env_name} must contain exactly two endpoints, got {raw:?}"
    );
    [parts[0].clone(), parts[1].clone()]
}

fn s3_target_record(
    target_id: &str,
    bucket: &str,
    prefix: &str,
    s3_endpoint: &str,
    fd_suffix: &str,
) -> Value {
    json!({
        "targetId": target_id,
        "kind": "s3",
        "bucket": bucket,
        "prefix": prefix,
        "endpointUrl": s3_endpoint,
        "region": "us-east-1",
        "failureDomain": format!("az-{fd_suffix}"),
        "quotaBytes": 100_000_000_i64,
    })
}

fn write_target_record(root: &Path, record: &Value) {
    let target_id = record["targetId"].as_str().unwrap();
    let dir = root.join(".backup-targets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{target_id}.json")),
        serde_json::to_vec_pretty(record).unwrap(),
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_node_files(
    dir: &Path,
    fleet_id: &str,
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
            "provider-e2e",
            "mutual-pin",
            true,
            now_ts,
        )
        .unwrap();

    write_node_config(&cfg_path, fleet_id, target_id, &custody, &fd_meta);
    cfg_path
}

fn write_node_config(
    cfg_path: &Path,
    fleet_id: &str,
    target_id: &str,
    custody: &Value,
    fd_meta: &Value,
) {
    std::fs::write(
        cfg_path,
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
}

fn spawn_sender_node(cfg: &Path, root: &Path, port: u16, creds: &S3Creds) -> ChildGuard {
    let mut cmd = Command::new(fed_bin());
    cmd.args([
        "--config",
        cfg.to_str().unwrap(),
        "--port",
        &port.to_string(),
    ])
    .env("DEEPSEEK_INFRA_ROOT", root)
    .env("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    .env("DEEPSEEK_FEDERATION_OPERATOR_TOKEN", OP_TOKEN_A)
    .env("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE", SIGNER_PASS)
    .env("AWS_ACCESS_KEY_ID", &creds.access_key)
    .env("AWS_SECRET_ACCESS_KEY", &creds.secret_key)
    .stdin(Stdio::null());
    ChildGuard(Some(cmd.spawn().unwrap()))
}

fn spawn_receiver_node(
    cfg: &Path,
    root: &Path,
    port: u16,
    cert_path: &Path,
    key_path: &Path,
    recovery_secret: &str,
    creds: &S3Creds,
) -> ChildGuard {
    let mut cmd = Command::new(fed_bin());
    cmd.args([
        "--config",
        cfg.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--allow-non-loopback",
        "--ssl-certfile",
        cert_path.to_str().unwrap(),
        "--ssl-keyfile",
        key_path.to_str().unwrap(),
        "--recovery-identity-stdin",
    ])
    .env("DEEPSEEK_INFRA_ROOT", root)
    .env("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    .env("DEEPSEEK_FEDERATION_OPERATOR_TOKEN", OP_TOKEN_B)
    .env("DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE", SIGNER_PASS)
    .env("AWS_ACCESS_KEY_ID", &creds.access_key)
    .env("AWS_SECRET_ACCESS_KEY", &creds.secret_key)
    .stdin(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        let mut sin = child.stdin.take().unwrap();
        sin.write_all(recovery_secret.as_bytes()).unwrap();
        sin.write_all(b"\n").unwrap();
    }
    ChildGuard(Some(child))
}

async fn wait_node_healthy(client: &reqwest::Client, base_url: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if client
            .get(format!("{base_url}/federation/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "federation node at {base_url} failed to become healthy"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn json_body(resp: reqwest::Response) -> Value {
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "failed to decode JSON (status {status}): {e}; body={}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

async fn create_gateway_backup_and_fetch_receipt(
    root_a: &Path,
    static_dir: &Path,
    policy_id: &str,
    target_record: &Value,
    creds_a: &S3Creds,
    note_text: &str,
) -> (Value, Arc<TargetS3Store>) {
    std::fs::write(root_a.join(".auth-token"), GW_TOKEN).unwrap();
    std::fs::create_dir_all(root_a.join(".projects/proj-fed")).unwrap();
    std::fs::write(
        root_a.join(".projects/proj-fed/project.json"),
        r#"{"id":"proj-fed","name":"Fed Provider E2E"}"#,
    )
    .unwrap();
    std::fs::write(root_a.join(".projects/proj-fed/plan.txt"), note_text).unwrap();
    std::fs::create_dir_all(root_a.join(".memory")).unwrap();
    std::fs::write(root_a.join(".memory/memories.json"), r#"{"items":[]}"#).unwrap();

    write_target_record(root_a, target_record);

    let backup_id = {
        let _env = EnvGuard::set(&[
            ("DEEPSEEK_INFRA_ROOT", root_a.to_string_lossy().into_owned()),
            ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
            ("AUTH_TOKEN", GW_TOKEN.to_string()),
            ("AUTH_DISABLED", String::new()),
            ("GO_CONTROL_ADDR", String::new()),
            ("DEEPSEEK_GO_CONTROL_URL", String::new()),
            ("AWS_ACCESS_KEY_ID", creds_a.access_key.clone()),
            ("AWS_SECRET_ACCESS_KEY", creds_a.secret_key.clone()),
        ]);

        let gw = create_production_app(static_dir).unwrap();
        let req = HttpRequest::builder()
            .method("POST")
            .uri(format!("/api/workspace/backup-policies/{policy_id}/run"))
            .header(header::HOST, "127.0.0.1:8080")
            .header(header::AUTHORIZATION, format!("Bearer {GW_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "2")
            .body(Body::from("{}"))
            .unwrap();
        let resp = gw.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        body["backupId"].as_str().unwrap().to_string()
    };

    let store_a = TargetS3Store::open_from_record_with_credentials(
        target_record,
        Some(creds_a.to_resolved()),
    )
    .unwrap();
    let receipt_bytes = store_a
        .get_bytes(&format!("receipts/{backup_id}.json"), 0, None)
        .await
        .unwrap()
        .expect("source receipt must exist in MinIO");
    let receipt: Value = serde_json::from_slice(&receipt_bytes).unwrap();
    (receipt, store_a)
}

async fn verify_remote_minio_objects(
    store_b: &TargetS3Store,
    store_a: &TargetS3Store,
    source_receipt: &Value,
    expected_min_objects: usize,
) {
    let objects = source_receipt["objects"].as_array().unwrap();
    assert!(!objects.is_empty());
    let mut expected_sha_by_key: HashMap<String, String> = HashMap::new();
    for item in objects {
        let dig = item["digest"].as_str().unwrap();
        let rel = format!("objects/sha256/{}/{dig}.age", &dig[..2]);
        let src_bytes = store_a.get_bytes(&rel, 0, None).await.unwrap().unwrap();
        let dst_bytes = store_b
            .get_bytes(&rel, 0, None)
            .await
            .unwrap()
            .expect("replicated ciphertext object missing on MinIO B");
        assert_eq!(dst_bytes.len(), src_bytes.len());
        assert_eq!(sha256_hex(&dst_bytes), dig);
        expected_sha_by_key.insert(rel, dig.to_string());
    }
    let page = store_b.list_objects("", None, 1000).await.unwrap();
    assert!(
        page.objects.len() >= expected_min_objects + objects.len(),
        "expected >= {} objects including receipts/commits/components, got {}",
        expected_min_objects + objects.len(),
        page.objects.len()
    );
    let obj_count_in_bucket = page
        .objects
        .iter()
        .filter(|o| o.key.contains("objects/sha256/"))
        .count();
    assert_eq!(
        obj_count_in_bucket,
        expected_sha_by_key.len(),
        "duplicate ciphertext objects detected in remote MinIO"
    );
}

#[tokio::test]
async fn two_fleet_four_minio_sigkill_rotation_and_signed_proofs() {
    if !minio_federation_configured() {
        return;
    }
    let endpoints_a = split_two_endpoints("DEEPSEEK_NATIVE_FED_FLEET_A_ENDPOINTS");
    let endpoints_b = split_two_endpoints("DEEPSEEK_NATIVE_FED_FLEET_B_ENDPOINTS");
    let fed_bucket = std::env::var("DEEPSEEK_NATIVE_FED_BUCKET")
        .expect("DEEPSEEK_NATIVE_FED_BUCKET must be set");

    let creds_a = S3Creds {
        access_key: std::env::var("AWS_ACCESS_KEY_ID").expect("AWS_ACCESS_KEY_ID must be set"),
        secret_key: std::env::var("AWS_SECRET_ACCESS_KEY")
            .expect("AWS_SECRET_ACCESS_KEY must be set"),
    };
    let creds_b = S3Creds {
        access_key: std::env::var("FEDERATION_MINIO_ROOT_USER")
            .expect("FEDERATION_MINIO_ROOT_USER must be set"),
        secret_key: std::env::var("FEDERATION_MINIO_ROOT_PASSWORD")
            .expect("FEDERATION_MINIO_ROOT_PASSWORD must be set"),
    };
    assert_ne!(
        creds_a.access_key, creds_b.access_key,
        "Fleet A and Fleet B MinIO credentials must stay distinct"
    );

    let tmp_a = tempfile::tempdir().unwrap();
    let tmp_b = tempfile::tempdir().unwrap();
    let static_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(static_dir.path().join("ui")).unwrap();
    std::fs::write(static_dir.path().join("ui/index.html"), "<!doctype html>").unwrap();

    let (recovery_secret, recovery_recipient) = ephemeral_identity();

    // Provision retention & backup policies for Fleet A (pol_a -> MinIO A, pol_b2 -> MinIO B).
    let ret_dir = tmp_a.path().join(".backup-retention");
    std::fs::create_dir_all(&ret_dir).unwrap();
    std::fs::write(
        ret_dir.join("ret_a.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "retentionPolicyId": "ret_a",
            "keepLast": 4,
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
    let pol_dir = tmp_a.path().join(".backup-policies");
    std::fs::create_dir_all(&pol_dir).unwrap();
    for (pol_id, target_id) in [("pol_a", "s3-a"), ("pol_b2", "s3-a2")] {
        std::fs::write(
            pol_dir.join(format!("{pol_id}.json")),
            serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "policyId": pol_id,
                "name": format!("Fed Policy {pol_id}"),
                "enabled": true,
                "targetId": target_id,
                "primaryTargetId": target_id,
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
    }

    let target_a1 = s3_target_record(
        "s3-a",
        &fed_bucket,
        "fleet-a-primary",
        &endpoints_a[0],
        "a1",
    );
    let target_a2 = s3_target_record(
        "s3-a2",
        &fed_bucket,
        "fleet-a-secondary",
        &endpoints_a[1],
        "a2",
    );
    let target_b1 = s3_target_record(
        "s3-b",
        &fed_bucket,
        "fleet-b-primary",
        &endpoints_b[0],
        "b1",
    );
    let target_b2 = s3_target_record(
        "s3-b2",
        &fed_bucket,
        "fleet-b-secondary",
        &endpoints_b[1],
        "b2",
    );
    write_target_record(tmp_b.path(), &target_b1);
    write_target_record(tmp_b.path(), &target_b2);

    let (receipt_1, store_a1) = create_gateway_backup_and_fetch_receipt(
        tmp_a.path(),
        static_dir.path(),
        "pol_a",
        &target_a1,
        &creds_a,
        "two-fleet four-minio phase 1 payload\n",
    )
    .await;

    let now = Utc::now();
    let now_ts = now.timestamp();
    let nb = (now - ChronoDuration::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let exp = (now + ChronoDuration::hours(2))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let (root_a, bundle_a1) =
        create_fleet_root_and_signer_material("fleet-a", SIGNER_PASS.as_bytes(), 1, &nb, &exp)
            .unwrap();
    let (root_b, bundle_b1) =
        create_fleet_root_and_signer_material("fleet-b", SIGNER_PASS.as_bytes(), 1, &nb, &exp)
            .unwrap();
    let meta_a =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-a", "siteClass": "region"});
    let meta_b =
        json!({"jurisdiction": "cn", "provider": "minio", "region": "cn-b", "siteClass": "region"});
    let custody_a =
        json!({"peerFleetId": "fleet-b", "mode": "COLD_CUSTODY", "actor": "provider-e2e"});
    let custody_b = json!({
        "peerFleetId": "fleet-a",
        "mode": "RECOVERY_CAPABLE",
        "actor": "provider-e2e",
        "ageRecipient": recovery_recipient,
    });

    let cfg_a = build_node_files(
        tmp_a.path(),
        "fleet-a",
        root_a.identity(),
        &bundle_a1,
        root_b.identity(),
        &meta_b,
        "s3-a",
        custody_a.clone(),
        meta_a.clone(),
        now_ts,
    );
    let cfg_b = build_node_files(
        tmp_b.path(),
        "fleet-b",
        root_b.identity(),
        &bundle_b1,
        root_a.identity(),
        &meta_a,
        "s3-b",
        custody_b.clone(),
        meta_b.clone(),
        now_ts,
    );

    let reg_a = PeerTrustRegistry::open(
        &tmp_a.path().join("node-fleet-a/peer_trust.sqlite3"),
        root_a.identity().clone(),
    )
    .unwrap();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b1["certificate"], "provider-e2e", now_ts)
        .unwrap();
    let reg_b = PeerTrustRegistry::open(
        &tmp_b.path().join("node-fleet-b/peer_trust.sqlite3"),
        root_b.identity().clone(),
    )
    .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a1["certificate"], "provider-e2e", now_ts)
        .unwrap();

    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let cert_pem = cert.pem();
    let cert_path = tmp_b.path().join("node-fleet-b/tls-cert.pem");
    let key_path = tmp_b.path().join("node-fleet-b/tls-key.pem");
    std::fs::write(&cert_path, &cert_pem).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();

    let port_a = free_loopback_port();
    let port_b = free_loopback_port();
    let base_a = format!("http://127.0.0.1:{port_a}");
    let base_b = format!("https://127.0.0.1:{port_b}");

    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(Certificate::from_pem(cert_pem.as_bytes()).unwrap())
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();

    let mut guard_a = spawn_sender_node(&cfg_a, tmp_a.path(), port_a, &creds_a);
    let mut guard_b = spawn_receiver_node(
        &cfg_b,
        tmp_b.path(),
        port_b,
        &cert_path,
        &key_path,
        &recovery_secret,
        &creds_b,
    );
    wait_node_healthy(&client, &base_a).await;
    wait_node_healthy(&client, &base_b).await;

    // 1. Bilateral readiness + challenge + ingress grant + declaration.
    let b_readiness = json_body(
        client
            .post(format!("{base_b}/federation/v1/peer/readiness"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let vr = client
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
    assert_eq!(vr.status(), StatusCode::OK);

    let ch = json_body(
        client
            .post(format!("{base_a}/federation/v1/operator/challenges"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"destinationFleetId":"fleet-b","sessionPurpose":"REMOTE_CUSTODY"}"#)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let ch_resp = json_body(
        client
            .post(format!("{base_b}/federation/v1/peer/challenges/respond"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"challenge": ch})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    let sess = client
        .post(format!("{base_a}/federation/v1/operator/challenges/verify"))
        .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&json!({"challenge": ch, "response": ch_resp})).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(sess.status(), StatusCode::OK);

    let prop_resp = json_body(
        client
            .post(format!("{base_a}/federation/v1/operator/transfers"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(
                    &json!({"destinationFleetId": "fleet-b", "sourceReceipt": receipt_1}),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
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
    let total_bytes = receipt_1["size"].as_u64().unwrap();

    let grant = json_body(
        client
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
            .unwrap(),
    )
    .await;
    let grant_id = grant["grantId"].as_str().unwrap().to_string();
    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/ingress-grants/verify"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grant": grant})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    assert_eq!(
        client
            .post(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}/declaration"
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&json!({"grantId": grant_id, "sourceReceipt": receipt_1}))
                    .unwrap(),
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // 2. Upload component 0, then SIGKILL receiver mid-transfer, respawn, reconcile & replay!
    let objects_1 = receipt_1["objects"].as_array().unwrap();
    assert!(!objects_1.is_empty());
    let first_dig = objects_1[0]["digest"].as_str().unwrap();
    let first_bytes = store_a1
        .get_bytes(
            &format!("objects/sha256/{}/{first_dig}.age", &first_dig[..2]),
            0,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        client
            .put(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}/components/{first_dig}?grantId={grant_id}&writeId=w-0"
            ))
            .body(first_bytes)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    guard_b.kill_and_wait();
    guard_b = spawn_receiver_node(
        &cfg_b,
        tmp_b.path(),
        port_b,
        &cert_path,
        &key_path,
        &recovery_secret,
        &creds_b,
    );
    wait_node_healthy(&client, &base_b).await;

    let rec_mid = json_body(
        client
            .get(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}?grantId={grant_id}"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(rec_mid["transferId"], transfer_id);

    // Replay same writeId=w-0 + upload remaining components to real MinIO D.
    for (idx, item) in objects_1.iter().enumerate() {
        let dig = item["digest"].as_str().unwrap();
        let cbytes = store_a1
            .get_bytes(&format!("objects/sha256/{}/{dig}.age", &dig[..2]), 0, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            client
                .put(format!(
                    "{base_b}/federation/v1/peer/transfers/{transfer_id}/components/{dig}?grantId={grant_id}&writeId=w-{idx}"
                ))
                .body(cbytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        client
            .get(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}?grantId={grant_id}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/transfers/{transfer_id}/remote-verifying"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&json!({"grantId": grant_id, "remoteTargetId": "s3-b"}))
                    .unwrap()
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // 3. Commit on Fleet B, SIGKILL Fleet B again post-commit, respawn, replay commit idempotently!
    let commit_1 = json_body(
        client
            .post(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}/commit"
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grantId": grant_id})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(commit_1["effectType"], "FEDERATED_REPLICA_COMMIT");
    assert_eq!(commit_1["converged"], true);

    guard_b.kill_and_wait();
    guard_b = spawn_receiver_node(
        &cfg_b,
        tmp_b.path(),
        port_b,
        &cert_path,
        &key_path,
        &recovery_secret,
        &creds_b,
    );
    wait_node_healthy(&client, &base_b).await;

    let commit_2 = json_body(
        client
            .post(format!(
                "{base_b}/federation/v1/peer/transfers/{transfer_id}/commit"
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grantId": grant_id})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(commit_1, commit_2);

    // Verify MinIO D bytes, SHA-256, and zero duplicate component keys directly.
    let store_b1 =
        TargetS3Store::open_from_record_with_credentials(&target_b1, Some(creds_b.to_resolved()))
            .unwrap();
    verify_remote_minio_objects(&store_b1, &store_a1, &receipt_1, 2).await;

    // 4. SIGKILL sender Fleet A, respawn, verify replica attestation + DR drill + cryptographic signatures.
    guard_a.kill_and_wait();
    guard_a = spawn_sender_node(&cfg_a, tmp_a.path(), port_a, &creds_a);
    wait_node_healthy(&client, &base_a).await;

    let rep_ver = json_body(
        client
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
            .unwrap(),
    )
    .await;
    assert_eq!(rep_ver["transfer"]["state"], "SUCCEEDED");
    assert_eq!(rep_ver["federatedCopy"]["status"], "FEDERATED_COMMITTED");

    let drill_1 = json_body(
        client
            .post(format!(
                "{base_b}/federation/v1/operator/transfers/{transfer_id}/dr-drills"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_B)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"requestId": "dr-req-minio-1"})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(drill_1["effectType"], "FEDERATED_DR_DRILL");
    assert_eq!(drill_1["productionRestoreResult"]["result"], "success");
    assert_eq!(drill_1["productionRestoreResult"]["cleanupCompleted"], true);

    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/transfers/{transfer_id}/dr-attestations/verify"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"attestation": drill_1["attestation"]})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let cert_b1_map = bundle_b1["certificate"].as_object().unwrap();
    let verify_iso = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    verify_federation_document(
        &commit_1["attestation"],
        cert_b1_map,
        root_b.identity(),
        REPLICA_ATTESTATION_SCHEMA,
        &verify_iso,
        PURPOSE_REPLICA_ATTESTATION,
    )
    .unwrap();
    verify_federation_document(
        &drill_1["attestation"],
        cert_b1_map,
        root_b.identity(),
        DR_DRILL_ATTESTATION_SCHEMA,
        &verify_iso,
        PURPOSE_DR_ATTESTATION,
    )
    .unwrap();

    // 5. Credential rotation (seq 1 -> seq 2), revoke seq 1, and replicate MinIO B -> MinIO E!
    guard_a.kill_and_wait();
    guard_b.kill_and_wait();

    let bundle_a2 = root_a
        .issue_online_signer_bundle(SIGNER_PASS.as_bytes(), 2, &nb, &exp)
        .unwrap();
    let bundle_b2 = root_b
        .issue_online_signer_bundle(SIGNER_PASS.as_bytes(), 2, &nb, &exp)
        .unwrap();
    let key_a1 = bundle_a1["certificate"]["signerKeyId"].as_str().unwrap();
    let key_b1 = bundle_b1["certificate"]["signerKeyId"].as_str().unwrap();

    let rot_ts = Utc::now().timestamp();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b2["certificate"], "rotation-op", rot_ts)
        .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a2["certificate"], "rotation-op", rot_ts)
        .unwrap();
    reg_a
        .revoke_online_signer(
            "fleet-b",
            key_b1,
            "rotation-op",
            "scheduled-rotation",
            rot_ts,
        )
        .unwrap();
    reg_b
        .revoke_online_signer(
            "fleet-a",
            key_a1,
            "rotation-op",
            "scheduled-rotation",
            rot_ts,
        )
        .unwrap();
    assert_eq!(
        reg_a
            .require_active_signer("fleet-b", key_b1, rot_ts, PURPOSE_REPLICA_ATTESTATION)
            .unwrap_err()
            .code,
        "FEDERATION_SIGNER_REVOKED"
    );
    assert_eq!(
        reg_b
            .require_active_signer("fleet-a", key_a1, rot_ts, PURPOSE_REPLICA_ATTESTATION)
            .unwrap_err()
            .code,
        "FEDERATION_SIGNER_REVOKED"
    );

    std::fs::write(
        tmp_a.path().join("node-fleet-a/signer.bundle.json"),
        serde_json::to_vec_pretty(&bundle_a2).unwrap(),
    )
    .unwrap();
    std::fs::write(
        tmp_b.path().join("node-fleet-b/signer.bundle.json"),
        serde_json::to_vec_pretty(&bundle_b2).unwrap(),
    )
    .unwrap();
    write_node_config(&cfg_a, "fleet-a", "s3-a2", &custody_a, &meta_a);
    write_node_config(&cfg_b, "fleet-b", "s3-b2", &custody_b, &meta_b);

    let (receipt_2, store_a2) = create_gateway_backup_and_fetch_receipt(
        tmp_a.path(),
        static_dir.path(),
        "pol_b2",
        &target_a2,
        &creds_a,
        "two-fleet four-minio rotated phase 2 payload\n",
    )
    .await;

    let _guard_a2 = spawn_sender_node(&cfg_a, tmp_a.path(), port_a, &creds_a);
    let _guard_b2 = spawn_receiver_node(
        &cfg_b,
        tmp_b.path(),
        port_b,
        &cert_path,
        &key_path,
        &recovery_secret,
        &creds_b,
    );
    wait_node_healthy(&client, &base_a).await;
    wait_node_healthy(&client, &base_b).await;

    let b_readiness_2 = json_body(
        client
            .post(format!("{base_b}/federation/v1/peer/readiness"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        b_readiness_2["signerKeyId"].as_str(),
        bundle_b2["certificate"]["signerKeyId"].as_str()
    );
    assert_eq!(
        client
            .post(format!("{base_a}/federation/v1/operator/readiness/verify"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(
                    &json!({"expectedPeerFleetId": "fleet-b", "attestation": b_readiness_2}),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let ch2 = json_body(
        client
            .post(format!("{base_a}/federation/v1/operator/challenges"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"destinationFleetId":"fleet-b","sessionPurpose":"REMOTE_CUSTODY"}"#)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let ch2_resp = json_body(
        client
            .post(format!("{base_b}/federation/v1/peer/challenges/respond"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"challenge": ch2})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        client
            .post(format!("{base_a}/federation/v1/operator/challenges/verify"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"challenge": ch2, "response": ch2_resp})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let prop2 = json_body(
        client
            .post(format!("{base_a}/federation/v1/operator/transfers"))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(
                    &json!({"destinationFleetId": "fleet-b", "sourceReceipt": receipt_2}),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    let tr2_id = prop2["transfer"]["transferId"]
        .as_str()
        .unwrap()
        .to_string();
    let grant2 = json_body(
        client
            .post(format!("{base_b}/federation/v1/peer/ingress-grants"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "sourceFleetId": "fleet-a",
                    "sessionNonce": ch2["nonce"],
                    "transferId": tr2_id,
                    "policyId": prop2["transfer"]["policyId"],
                    "backupId": prop2["transfer"]["backupId"],
                    "objectSetDigest": prop2["objectSetDigest"],
                    "totalBytes": receipt_2["size"],
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    let gid2 = grant2["grantId"].as_str().unwrap().to_string();
    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/ingress-grants/verify"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grant": grant2})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!(
                "{base_b}/federation/v1/peer/transfers/{tr2_id}/declaration"
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&json!({"grantId": gid2, "sourceReceipt": receipt_2})).unwrap(),
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for (idx, item) in receipt_2["objects"].as_array().unwrap().iter().enumerate() {
        let dig = item["digest"].as_str().unwrap();
        let cbytes = store_a2
            .get_bytes(&format!("objects/sha256/{}/{dig}.age", &dig[..2]), 0, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            client
                .put(format!(
                    "{base_b}/federation/v1/peer/transfers/{tr2_id}/components/{dig}?grantId={gid2}&writeId=r2-{idx}"
                ))
                .body(cbytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        client
            .get(format!(
                "{base_b}/federation/v1/peer/transfers/{tr2_id}?grantId={gid2}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/transfers/{tr2_id}/remote-verifying"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grantId": gid2, "remoteTargetId": "s3-b2"})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let commit2_phase = json_body(
        client
            .post(format!(
                "{base_b}/federation/v1/peer/transfers/{tr2_id}/commit"
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"grantId": gid2})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(commit2_phase["converged"], true);

    let store_b2 =
        TargetS3Store::open_from_record_with_credentials(&target_b2, Some(creds_b.to_resolved()))
            .unwrap();
    verify_remote_minio_objects(&store_b2, &store_a2, &receipt_2, 2).await;

    let rep_ver_2 = json_body(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/transfers/{tr2_id}/replica-attestations/verify"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "attestation": commit2_phase["attestation"],
                    "remoteReceiptBase64": commit2_phase["remoteReceiptBase64"],
                    "remoteCommitBase64": commit2_phase["remoteCommitBase64"],
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(rep_ver_2["transfer"]["state"], "SUCCEEDED");

    let drill_2 = json_body(
        client
            .post(format!(
                "{base_b}/federation/v1/operator/transfers/{tr2_id}/dr-drills"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_B)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"requestId": "dr-req-minio-2"})).unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(drill_2["productionRestoreResult"]["result"], "success");
    assert_eq!(
        client
            .post(format!(
                "{base_a}/federation/v1/operator/transfers/{tr2_id}/dr-attestations/verify"
            ))
            .header(OPERATOR_TOKEN_HEADER, OP_TOKEN_A)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json!({"attestation": drill_2["attestation"]})).unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let cert_b2_map = bundle_b2["certificate"].as_object().unwrap();
    let verify_iso_2 = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    verify_federation_document(
        &commit2_phase["attestation"],
        cert_b2_map,
        root_b.identity(),
        REPLICA_ATTESTATION_SCHEMA,
        &verify_iso_2,
        PURPOSE_REPLICA_ATTESTATION,
    )
    .unwrap();
    verify_federation_document(
        &drill_2["attestation"],
        cert_b2_map,
        root_b.identity(),
        DR_DRILL_ATTESTATION_SCHEMA,
        &verify_iso_2,
        PURPOSE_DR_ATTESTATION,
    )
    .unwrap();
}

//! End-to-end integration tests for S3 target stores across the native gateway:
//! - `POST /api/workspace/backup-policies/{policy_id}/run` (publish to S3)
//! - `GET /api/workspace/backup-catalog?targetId=...` (fold remote S3 catalog)
//! - `POST|DELETE /api/workspace/backup-catalog/{backup_id}/pin`
//! - `POST /api/workspace/backups/{backup_id}/scrub`
//! - `POST /api/workspace/backups/{backup_id}/verify-unlock`
//! - `POST /api/workspace/retention/preview` & `POST /api/workspace/retention/apply`
//! - `POST /api/workspace/disaster-recovery/audit`
//! - `POST /api/workspace/backup-rebalances`
//! - `POST /api/workspace/backup-policies/{policy_id}/promote-primary`
//! - `POST /api/workspace/restores/from-target`, `.../fetch`, and `.../failover/{restore_id}`

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use base64::Engine as _;
use deepseek_gateway::create_production_app;
use deepseek_policy::backup_retention::chrono::Utc;
use deepseek_policy::backup_unlock::ephemeral_identity;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const TEST_TOKEN: &str = "s3-target-routes-test-token";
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
    saw_sigv4: bool,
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

fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for part in query.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let dk = percent_encoding::percent_decode_str(k)
            .decode_utf8_lossy()
            .into_owned();
        if dk == name {
            return Some(
                percent_encoding::percent_decode_str(v)
                    .decode_utf8_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

fn has_query_flag(query: &str, name: &str) -> bool {
    query.split('&').any(|part| {
        let (k, _) = part.split_once('=').unwrap_or((part, ""));
        k == name
    })
}

fn normalize_etag_cmp(raw: &str) -> String {
    raw.trim().trim_matches('"').to_string()
}

fn s3_response(
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
) -> Response {
    let mut resp = Response::builder().status(status);
    resp = resp.header(header::DATE, http_now_date());
    for (k, v) in headers {
        if let Ok(name) = HeaderName::from_bytes(k.as_bytes()) {
            if let Ok(val) = HeaderValue::from_str(&v) {
                resp = resp.header(name, val);
            }
        }
    }
    resp.body(Body::from(body)).unwrap()
}

async fn mock_s3_bucket_handler(
    State(state): State<Arc<Mutex<MockS3State>>>,
    method: Method,
    AxumPath(_bucket): AxumPath<String>,
    RawQuery(raw_q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = raw_q.unwrap_or_default();
    let has_auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("AWS4-HMAC-SHA256 "));
    let mut guard = state.lock().unwrap();
    if has_auth {
        guard.saw_sigv4 = true;
    }

    if method == Method::GET && has_query_flag(&query, "versioning") {
        let xml = b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
        return s3_response(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            xml.to_vec(),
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
            .and_then(|tok| keys.iter().position(|k| k == tok).map(|i| i + 1))
            .unwrap_or(0);
        let end = (start + max_keys).min(keys.len());
        let slice = &keys[start..end];
        let truncated = end < keys.len();
        let mut xml = String::from("<ListBucketResult>");
        xml.push_str(&format!(
            "<IsTruncated>{}</IsTruncated>",
            if truncated { "true" } else { "false" }
        ));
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
        return s3_response(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            xml.into_bytes(),
        );
    }

    s3_response(StatusCode::NOT_FOUND, vec![], Vec::new())
}

async fn mock_s3_object_handler(
    State(state): State<Arc<Mutex<MockS3State>>>,
    method: Method,
    AxumPath((_bucket, key)): AxumPath<(String, String)>,
    RawQuery(raw_q): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let query = raw_q.unwrap_or_default();
    let has_auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("AWS4-HMAC-SHA256 "));
    let hdr_val = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
    };
    let mut guard = state.lock().unwrap();
    if has_auth {
        guard.saw_sigv4 = true;
    }

    if method == Method::POST && has_query_flag(&query, "uploads") {
        guard.next_upload_seq += 1;
        let up_id = format!("up-{}", guard.next_upload_seq);
        guard.uploads.insert(
            up_id.clone(),
            MockUpload {
                meta_sha256: hdr_val("x-amz-meta-sha256"),
                parts: BTreeMap::new(),
            },
        );
        let xml = format!(
            "<InitiateMultipartUploadResult><UploadId>{}</UploadId></InitiateMultipartUploadResult>",
            escape_xml(&up_id)
        );
        return s3_response(
            StatusCode::OK,
            vec![("content-type", "application/xml".into())],
            xml.into_bytes(),
        );
    }

    if method == Method::POST {
        if let Some(up_id) = query_param(&query, "uploadId") {
            if hdr_val("if-none-match").as_deref() == Some("*") && guard.objects.contains_key(&key)
            {
                return s3_response(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
            }
            let Some(up) = guard.uploads.remove(&up_id) else {
                return s3_response(
                    StatusCode::NOT_FOUND,
                    vec![],
                    b"<Error><Code>NoSuchUpload</Code></Error>".to_vec(),
                );
            };
            let mut combined = Vec::new();
            for (_num, pbytes) in up.parts {
                combined.extend_from_slice(&pbytes);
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
            return s3_response(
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
                    return s3_response(
                        StatusCode::NOT_FOUND,
                        vec![],
                        b"<Error><Code>NoSuchUpload</Code></Error>".to_vec(),
                    );
                };
                let petag = format!("\"{}\"", sha256_hex(&body));
                up.parts.insert(pnum, body.to_vec());
                return s3_response(StatusCode::OK, vec![("etag", petag)], Vec::new());
            }

            if hdr_val("if-none-match").as_deref() == Some("*") && guard.objects.contains_key(&key)
            {
                return s3_response(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
            }
            if let Some(exp) = hdr_val("if-match") {
                let matched = guard
                    .objects
                    .get(&key)
                    .is_some_and(|o| normalize_etag_cmp(&o.etag) == normalize_etag_cmp(&exp));
                if !matched {
                    return s3_response(StatusCode::PRECONDITION_FAILED, vec![], Vec::new());
                }
            }
            let etag = format!("\"{}\"", sha256_hex(&body));
            let csum = hdr_val("x-amz-checksum-sha256").unwrap_or_else(|| b64_sha256(&body));
            guard.objects.insert(
                key,
                MockObj {
                    bytes: body.to_vec(),
                    etag: etag.clone(),
                    meta_sha256: hdr_val("x-amz-meta-sha256"),
                    checksum_sha256: csum,
                },
            );
            s3_response(StatusCode::OK, vec![("etag", etag)], Vec::new())
        }
        Method::HEAD => {
            let Some(obj) = guard.objects.get(&key) else {
                return s3_response(StatusCode::NOT_FOUND, vec![], Vec::new());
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
            s3_response(StatusCode::OK, hdrs, Vec::new())
        }
        Method::GET => {
            let Some(obj) = guard.objects.get(&key) else {
                return s3_response(StatusCode::NOT_FOUND, vec![], Vec::new());
            };
            if let Some(range_raw) = hdr_val("range") {
                if let Some(spec) = range_raw.strip_prefix("bytes=") {
                    let (s_str, e_str) = spec.split_once('-').unwrap_or((spec, ""));
                    let start = s_str.parse::<usize>().unwrap_or(0);
                    if start >= obj.bytes.len() {
                        return s3_response(
                            StatusCode::OK,
                            vec![("etag", obj.etag.clone())],
                            Vec::new(),
                        );
                    }
                    let end = if e_str.is_empty() {
                        obj.bytes.len() - 1
                    } else {
                        e_str
                            .parse::<usize>()
                            .unwrap_or(obj.bytes.len() - 1)
                            .min(obj.bytes.len() - 1)
                    };
                    return s3_response(
                        StatusCode::PARTIAL_CONTENT,
                        vec![("etag", obj.etag.clone())],
                        obj.bytes[start..=end].to_vec(),
                    );
                }
            }
            s3_response(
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
            s3_response(StatusCode::NO_CONTENT, vec![], Vec::new())
        }
        _ => s3_response(StatusCode::METHOD_NOT_ALLOWED, vec![], Vec::new()),
    }
}

async fn spawn_mock_s3() -> (String, Arc<Mutex<MockS3State>>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(Mutex::new(MockS3State::default()));
    let app = Router::new()
        .route("/:bucket", any(mock_s3_bucket_handler))
        .route("/:bucket/*key", any(mock_s3_object_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state, handle)
}

struct Fixture {
    _env: EnvGuard,
    dir: tempfile::TempDir,
    static_dir: tempfile::TempDir,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let static_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(static_dir.path().join("ui")).unwrap();
        std::fs::write(static_dir.path().join("ui/index.html"), "<!doctype html>").unwrap();
        let root = dir.path();
        std::fs::write(root.join(".auth-token"), TEST_TOKEN).unwrap();
        let env = EnvGuard::set(&[
            ("DEEPSEEK_INFRA_ROOT", root.to_string_lossy().into_owned()),
            ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
            ("AUTH_TOKEN", TEST_TOKEN.to_string()),
            ("AUTH_DISABLED", String::new()),
            ("AUTH_ALLOWED_HOSTS", String::new()),
            ("HOST", String::new()),
            ("GO_CONTROL_ADDR", String::new()),
            ("DEEPSEEK_GO_CONTROL_URL", String::new()),
            ("AWS_ACCESS_KEY_ID", "test-access-key".to_string()),
            ("AWS_SECRET_ACCESS_KEY", "test-secret-key".to_string()),
            ("AWS_SESSION_TOKEN", String::new()),
        ]);
        let app = create_production_app(static_dir.path()).unwrap();
        Self {
            _env: env,
            dir,
            static_dir,
            app,
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let _ = &self.static_dir;
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:8080")
            .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        let req_body = match body {
            Some(val) => {
                let bytes = serde_json::to_vec(&val).unwrap();
                builder = builder
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, bytes.len().to_string());
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(builder.body(req_body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null);
        (status, parsed)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_target_end_to_end_publish_catalog_retention_audit_rebalance_promote_restore_failover() {
    let (s3_endpoint, s3_state, _s3_handle) = spawn_mock_s3().await;
    let fix = Fixture::new();
    let root = fix.root();
    let (identity_secret, recipient) = ephemeral_identity();

    std::fs::create_dir_all(root.join(".memory")).unwrap();
    std::fs::write(
        root.join(".memory/memories.json"),
        r#"{"items":[{"id":"m1","text":"S3 native end-to-end"}]}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".projects/p1")).unwrap();
    std::fs::write(root.join(".projects/p1/note.txt"), "hello s3 backup\n").unwrap();

    let targets_dir = root.join(".backup-targets");
    std::fs::create_dir_all(&targets_dir).unwrap();
    std::fs::write(
        targets_dir.join("s3-primary.json"),
        serde_json::to_vec(&json!({
            "targetId": "s3-primary",
            "kind": "s3",
            "bucket": "bkt",
            "prefix": "pref-a",
            "endpointUrl": s3_endpoint,
            "region": "us-east-1",
            "failureDomain": "az-a",
            "quotaBytes": 10_000_000_i64,
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        targets_dir.join("s3-replica.json"),
        serde_json::to_vec(&json!({
            "targetId": "s3-replica",
            "kind": "s3",
            "bucket": "bkt",
            "prefix": "pref-b",
            "endpointUrl": s3_endpoint,
            "region": "us-east-1",
            "failureDomain": "az-b",
            "quotaBytes": 10_000_000_i64,
        }))
        .unwrap(),
    )
    .unwrap();

    let ret_dir = root.join(".backup-retention");
    std::fs::create_dir_all(&ret_dir).unwrap();
    std::fs::write(
        ret_dir.join("ret_s3.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "retentionPolicyId": "ret_s3",
            "keepLast": 1,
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

    let pol_dir = root.join(".backup-policies");
    std::fs::create_dir_all(&pol_dir).unwrap();
    std::fs::write(
        pol_dir.join("pol_s3.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "policyId": "pol_s3",
            "name": "S3 Native Policy",
            "enabled": true,
            "targetId": "s3-primary",
            "primaryTargetId": "s3-primary",
            "retentionPolicyId": "ret_s3",
            "schedule": {"cron": "0 3 * * *", "timezone": "UTC"},
            "scope": {"mode": "full", "coveragePolicy": "best-effort", "includeExternalState": false},
            "frontendMirror": {"mode": "best-effort"},
            "protection": {"mode": "age-recipient", "recipients": [recipient]},
            "replication": {
                "enabled": true,
                "minFailureDomains": 2,
                "targets": [
                    {"targetId": "s3-primary", "mode": "required"},
                    {"targetId": "s3-replica", "mode": "required"}
                ]
            },
            "retry": {"maxAttempts": 2, "initialBackoffSeconds": 30, "maxBackoffSeconds": 60},
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. Policy manual run -> S3 object-set upload + receipt + commit + catalog + DR ledger
    let (st_run1, run1) = fix
        .call(
            "POST",
            "/api/workspace/backup-policies/pol_s3/run",
            Some(json!({})),
        )
        .await;
    assert_eq!(st_run1, StatusCode::OK, "run1={run1}");
    assert_eq!(run1["phase"], "complete");
    assert_eq!(run1["targetId"], "s3-primary");
    assert_eq!(run1["storageProtocol"], "object-set-v1");
    let backup1 = run1["backupId"].as_str().unwrap().to_string();
    {
        let st = s3_state.lock().unwrap();
        assert!(st.saw_sigv4);
        assert!(st.objects.contains_key("pref-a/catalog/head.json"));
        assert!(st.objects.contains_key("pref-a/control/head.json"));
        assert!(
            st.objects
                .contains_key(&format!("pref-a/receipts/{backup1}.json"))
        );
    }

    // 2. Catalog read + pin/unpin + scrub + verify-unlock on S3
    let (st_cat, cat) = fix
        .call(
            "GET",
            "/api/workspace/backup-catalog?targetId=s3-primary",
            None,
        )
        .await;
    assert_eq!(st_cat, StatusCode::OK, "cat={cat}");
    assert_eq!(cat["targetKind"], "s3");
    assert_eq!(cat["chainValid"], true);
    assert_eq!(cat["backups"].as_array().unwrap().len(), 1);

    let (st_pin, pin) = fix
        .call(
            "POST",
            &format!("/api/workspace/backup-catalog/{backup1}/pin"),
            None,
        )
        .await;
    assert_eq!(st_pin, StatusCode::OK, "pin={pin}");
    assert_eq!(pin["pinned"], true);

    let (st_unpin, unpin) = fix
        .call(
            "DELETE",
            &format!("/api/workspace/backup-catalog/{backup1}/pin"),
            None,
        )
        .await;
    assert_eq!(st_unpin, StatusCode::OK, "unpin={unpin}");
    assert_eq!(unpin["pinned"], false);

    let (st_scrub, scrub) = fix
        .call(
            "POST",
            &format!("/api/workspace/backups/{backup1}/scrub"),
            None,
        )
        .await;
    assert_eq!(st_scrub, StatusCode::OK, "scrub={scrub}");
    assert_eq!(scrub["ok"], true);

    let (st_unlock, unlock) = fix
        .call(
            "POST",
            &format!("/api/workspace/backups/{backup1}/verify-unlock"),
            Some(json!({"identity": identity_secret})),
        )
        .await;
    assert_eq!(st_unlock, StatusCode::OK, "unlock={unlock}");
    assert_eq!(unlock["ok"], true);

    // 3. Second backup + retention preview/apply over S3
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (st_run2, run2) = fix
        .call(
            "POST",
            "/api/workspace/backup-policies/pol_s3/run",
            Some(json!({})),
        )
        .await;
    assert_eq!(st_run2, StatusCode::OK, "run2={run2}");
    let backup2 = run2["backupId"].as_str().unwrap().to_string();
    assert_ne!(backup1, backup2);
    // Run2 auto-applies retention keeping latest backup2 and trashing backup1.
    let trashed_during_run2: Vec<String> = run2["retention"]["applied"]["trashed"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert!(
        trashed_during_run2.contains(&backup1),
        "expected {backup1} trashed in run2 retention: {run2}"
    );

    let (st_prev, prev) = fix
        .call(
            "POST",
            "/api/workspace/retention/preview",
            Some(json!({"policyId": "pol_s3"})),
        )
        .await;
    assert_eq!(st_prev, StatusCode::OK, "prev={prev}");
    assert_eq!(prev["keep"], json!([backup2]));

    let (st_apply, apply) = fix
        .call(
            "POST",
            "/api/workspace/retention/apply",
            Some(json!({"policyId": "pol_s3"})),
        )
        .await;
    assert_eq!(st_apply, StatusCode::OK, "apply={apply}");

    // 4. DR Audit over S3
    let (st_aud, aud) = fix
        .call(
            "POST",
            "/api/workspace/disaster-recovery/audit",
            Some(json!({"targetId": "s3-primary"})),
        )
        .await;
    assert_eq!(st_aud, StatusCode::OK, "audit={aud}");
    assert_eq!(aud["status"], "completed");
    assert_eq!(aud["anomalies"], json!([]));
    assert!(aud["recoveryPointsFound"].as_u64().unwrap_or(0) >= 1);

    // 5. Rebalance to S3 replica target (s3-replica)
    let (st_reb, reb) = fix
        .call(
            "POST",
            "/api/workspace/backup-rebalances",
            Some(json!({"policyId": "pol_s3"})),
        )
        .await;
    assert_eq!(st_reb, StatusCode::OK, "rebalance={reb}");
    assert_eq!(reb["status"], "completed");
    assert!(reb["jobsCreated"].as_u64().unwrap_or(0) >= 1);
    {
        let st = s3_state.lock().unwrap();
        assert!(
            st.objects.keys().any(|k| k.starts_with("pref-b/events/")),
            "expected catalog events replicated to pref-b"
        );
    }

    // 6. Promote S3 replica to primary (probes live S3 liveness via TargetStore::S3)
    // Mark backup2 healthy on s3-replica in DR ledger if needed? Rebalance just recorded it!
    let dr_conn = Connection::open(root.join(".backup-dr/evidence.sqlite3")).unwrap();
    let replica_rows: i64 = dr_conn
        .query_row(
            "SELECT COUNT(*) FROM recovery_point_copies WHERE target_id = 's3-replica' AND state = 'healthy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(replica_rows >= 1);
    drop(dr_conn);

    // Ensure s3-replica also has any later point copied (run rebalance twice if needed).
    let _ = fix
        .call(
            "POST",
            "/api/workspace/backup-rebalances",
            Some(json!({"policyId": "pol_s3"})),
        )
        .await;
    let (st_prom, prom) = fix
        .call(
            "POST",
            "/api/workspace/backup-policies/pol_s3/promote-primary",
            Some(json!({"targetId": "s3-replica"})),
        )
        .await;
    assert_eq!(st_prom, StatusCode::OK, "promote={prom}");
    assert_eq!(prom["status"], "promoted");
    assert_eq!(prom["newPrimaryTargetId"], "s3-replica");
    assert_eq!(prom["promotedPrimaryTargetId"], "s3-replica");
    let (st_cont, cont) = fix
        .call(
            "GET",
            "/api/workspace/backup-policies/pol_s3/continuity",
            None,
        )
        .await;
    assert_eq!(st_cont, StatusCode::OK, "continuity={cont}");
    assert_eq!(cont["activeWriteTargetId"], "s3-replica");

    // 7. Remote restore from S3 -> fetch -> failover to s3-replica
    let (st_rst, rst) = fix
        .call(
            "POST",
            "/api/workspace/restores/from-target",
            Some(json!({
                "targetId": "s3-primary",
                "backupId": backup2,
                "selection": {"contributors": ["projects"], "projectIds": ["p1"]},
            })),
        )
        .await;
    assert_eq!(st_rst, StatusCode::OK, "from-target={rst}");
    let restore_id = rst["restoreId"].as_str().unwrap().to_string();
    assert_eq!(rst["phase"], "fetching-controls");

    let (st_fetch, fetched) = fix
        .call(
            "POST",
            &format!("/api/workspace/restores/{restore_id}/fetch"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st_fetch, StatusCode::OK, "fetch={fetched}");
    assert_eq!(fetched["phase"], "controls-fetched");

    let session_path = root
        .join(".restore-staging")
        .join(&restore_id)
        .join("remote-fetch.json");
    let mut sess_val: Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
    sess_val["recoveryPlan"] = json!({
        "maxFailovers": 3,
        "orderedCandidates": [
            {"targetId": "s3-primary"},
            {"targetId": "s3-replica"},
        ],
    });
    std::fs::write(&session_path, serde_json::to_vec_pretty(&sess_val).unwrap()).unwrap();

    let (st_fo, fo) = fix
        .call(
            "POST",
            &format!("/api/workspace/disaster-recovery/failover/{restore_id}"),
            Some(json!({"reason": "network-unavailable"})),
        )
        .await;
    assert_eq!(st_fo, StatusCode::OK, "failover={fo}");
    assert_eq!(fo["activeSourceTargetId"], "s3-replica");
    assert_eq!(fo["previousSourceTargetId"], "s3-primary");

    let st = s3_state.lock().unwrap();
    assert!(
        !st.objects
            .keys()
            .any(|k| k.starts_with(&format!("pref-a/holds/restore/{restore_id}-0.json"))),
        "old S3 hold should be deleted after failover"
    );
    assert!(
        st.objects
            .keys()
            .any(|k| k.starts_with(&format!("pref-b/holds/restore/{restore_id}-fo1"))),
        "new S3 hold should exist on failover replica target"
    );
}

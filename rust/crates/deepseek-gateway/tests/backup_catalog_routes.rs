//! `GET /api/workspace/backup-catalog` through the production router (S2).
//!
//! Seeds a hash-chained `catalog-v1.jsonl` directly in Rust and pins the native
//! router's response bodies, key order, governance fold, orphan/missing scan,
//! health evaluation, and read-only invariants against the frozen 5.0.0 contract.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use deepseek_policy::backup_mirror::sha256_hex;
use deepseek_policy::python_json::dumps_compact;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "backup-catalog-route-token";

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
                unsafe { std::env::set_var(name, value) }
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

struct Fixture {
    root: tempfile::TempDir,
    _static_root: tempfile::TempDir,
    _env: EnvGuard,
    app: axum::Router,
}
impl Fixture {
    fn new() -> Self {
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
            ("DEEPSEEK_RUNTIME_MODE", String::new()),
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

    fn path(&self) -> &Path {
        self.root.path()
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        token: bool,
    ) -> (StatusCode, Vec<u8>, Option<String>, Option<String>) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1");
        if token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let header_value = |name: axum::http::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let allow = header_value(header::ALLOW);
        let acam = header_value(header::ACCESS_CONTROL_ALLOW_METHODS);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec(), allow, acam)
    }
}

fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found.sort();
    found
}

fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        found.push(relative);
        if path.is_dir() {
            walk(root, &path, found);
        }
    }
}

/// Replaces the single wall-clock field so two runs compare byte-for-byte.
fn normalize(body: &str) -> String {
    let marker = "\"evaluatedAt\":\"";
    let Some(start) = body.find(marker) else {
        return body.to_string();
    };
    let from = start + marker.len();
    let Some(len) = body[from..].find('"') else {
        return body.to_string();
    };
    format!("{}<evaluatedAt>{}", &body[..from], &body[from + len..])
}

struct Case {
    name: &'static str,
    method: &'static str,
    uri: &'static str,
    token: bool,
}

const CASES: &[Case] = &[
    Case {
        name: "get",
        method: "GET",
        uri: "/api/workspace/backup-catalog",
        token: true,
    },
    Case {
        name: "get-policy",
        method: "GET",
        uri: "/api/workspace/backup-catalog?policyId=pol-a",
        token: true,
    },
    Case {
        name: "get-policy-unknown",
        method: "GET",
        uri: "/api/workspace/backup-catalog?policyId=nope",
        token: true,
    },
    Case {
        name: "get-policy-empty",
        method: "GET",
        uri: "/api/workspace/backup-catalog?policyId=",
        token: true,
    },
    Case {
        name: "get-target-explicit",
        method: "GET",
        uri: "/api/workspace/backup-catalog?targetId=managed-local",
        token: true,
    },
    Case {
        name: "get-target-empty",
        method: "GET",
        uri: "/api/workspace/backup-catalog?targetId=",
        token: true,
    },
    Case {
        name: "get-target-unknown",
        method: "GET",
        uri: "/api/workspace/backup-catalog?targetId=does-not-exist",
        token: true,
    },
    Case {
        name: "get-bare-target-name",
        method: "GET",
        uri: "/api/workspace/backup-catalog?targetId",
        token: true,
    },
    Case {
        name: "put-method-not-allowed",
        method: "PUT",
        uri: "/api/workspace/backup-catalog",
        token: true,
    },
    Case {
        name: "post-catch-all",
        method: "POST",
        uri: "/api/workspace/backup-catalog",
        token: true,
    },
    Case {
        name: "options-global",
        method: "OPTIONS",
        uri: "/api/workspace/backup-catalog",
        token: true,
    },
    Case {
        name: "no-token",
        method: "GET",
        uri: "/api/workspace/backup-catalog",
        token: false,
    },
];

/// Formats the current UTC time as `YYYY-MM-DDTHH:MM:SSZ` without extra crates.
fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix time")
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let hour = time_of_day / 3600;
    let minute = (time_of_day % 3600) / 60;
    let second = time_of_day % 60;
    // Howard Hinnant's civil_from_days algorithm (exact proleptic Gregorian UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn append_catalog_entry(
    backup_root: &Path,
    entry_type: &str,
    payload: Value,
    recorded_at: &str,
    previous_hash: &mut String,
) {
    let body = json!({
        "type": entry_type,
        "payload": payload,
        "previousEntryHash": *previous_hash,
    });
    let entry_hash = sha256_hex(dumps_compact(&body).as_bytes());
    let entry = json!({
        "schemaVersion": 1,
        "type": entry_type,
        "payload": payload,
        "previousEntryHash": *previous_hash,
        "entryHash": entry_hash,
        "recordedAt": recorded_at,
        "targetGeneration": 0,
        "writerFencingToken": 0,
    });
    let event_dir = backup_root.join("events").join(&entry_hash[..2]);
    std::fs::create_dir_all(&event_dir).expect("events dir");
    std::fs::write(
        event_dir.join(format!("{entry_hash}.json")),
        format!("{}\n", serde_json::to_string_pretty(&entry).unwrap()),
    )
    .expect("event file");

    let catalog_dir = backup_root.join("catalog");
    std::fs::create_dir_all(&catalog_dir).expect("catalog dir");
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(catalog_dir.join("catalog-v1.jsonl"))
        .expect("catalog file");
    writeln!(file, "{}", dumps_compact(&entry)).expect("append catalog line");
    *previous_hash = entry_hash;
}

/// Seeds the real catalog directly in Rust and returns the timestamp used for
/// `bk-legacy` / `bk-set` scrub & unlock entries.
fn seed_catalog(workspace_root: &Path) -> String {
    let root = workspace_root.join(".backups");
    let now_iso = utc_now_iso();
    let digest_a = "a".repeat(64);
    let digest_b = "b".repeat(64);
    let digest_c = "c".repeat(64);
    let digest_d = "d".repeat(64);
    for digest in [&digest_a, &digest_b] {
        let path = root
            .join("objects/sha256")
            .join(&digest[..2])
            .join(format!("{digest}.age"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"ciphertext").unwrap();
    }
    let orphan = root
        .join("objects/sha256")
        .join(&digest_c[..2])
        .join(format!("{digest_c}.age"));
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(orphan, b"orphan").unwrap();
    std::fs::create_dir_all(root.join("backups")).unwrap();
    std::fs::write(root.join("backups/legacy.dsibackup"), b"legacy").unwrap();

    let legacy = json!({
        "backupId": "bk-legacy",
        "createdAt": "2026-10-01T00:00:01Z",
        "policyId": "pol-a",
        "filename": "bk-legacy.age",
        "objectDigest": digest_a,
        "ciphertextSha256": digest_a,
        "size": 10,
        "creationVerified": true,
        "targetId": "managed-local",
    });
    let object_set = json!({
        "backupId": "bk-set",
        "createdAt": "2026-10-02T00:00:01Z",
        "policyId": "pol-b",
        "filename": "bk-set.age",
        "storageProtocol": "object-set-v1",
        "objects": [
            {"digest": digest_a, "size": 10, "role": "ciphertext"},
            {"digest": digest_b, "size": 20, "role": "control"},
        ],
        "objectSetDigest": "2c5aa22b02b870b064bf03c193facbf6d355631a2db9b049d8559ca3f6a81339",
        "controlObjectDigest": digest_b,
        "creationVerified": false,
        "targetId": "managed-local",
    });
    let broken = json!({
        "backupId": "bk-broken",
        "createdAt": "2026-10-03T00:00:01Z",
        "policyId": "pol-b",
        "filename": "bk-broken.age",
        "storageProtocol": "object-set-v1",
        "objects": [{"digest": digest_c, "size": 5, "role": "ciphertext"}],
        "objectSetDigest": "f".repeat(64),
        "controlObjectDigest": digest_c,
        "creationVerified": false,
        "targetId": "managed-local",
    });
    let trashed = json!({
        "backupId": "bk-trashed",
        "createdAt": "2026-10-04T00:00:01Z",
        "policyId": "pol-a",
        "filename": "bk-trashed.age",
        "objectDigest": digest_c,
        "ciphertextSha256": digest_c,
        "size": 4,
        "creationVerified": false,
        "targetId": "managed-local",
    });
    let deleted = json!({
        "backupId": "bk-deleted",
        "createdAt": "2026-10-05T00:00:01Z",
        "policyId": "pol-a",
        "filename": "bk-deleted.age",
        "objectDigest": digest_d,
        "ciphertextSha256": digest_d,
        "size": 3,
        "creationVerified": false,
        "targetId": "managed-local",
    });

    let mut head = "0".repeat(64);
    for receipt in [&legacy, &object_set, &broken, &trashed, &deleted] {
        append_catalog_entry(&root, "receipt", receipt.clone(), &now_iso, &mut head);
    }
    append_catalog_entry(
        &root,
        "pin",
        json!({"backupId": "bk-legacy", "pinned": true}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "scrub",
        json!({"backupId": "bk-legacy", "detail": "ok", "ok": true, "scrubbedAt": now_iso}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "unlock-verified",
        json!({"backupId": "bk-legacy", "userUnlockVerifiedAt": now_iso}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "scrub",
        json!({"backupId": "bk-set", "detail": "bad", "ok": false, "scrubbedAt": now_iso}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "trash",
        json!({"backupId": "bk-trashed", "retentionRunId": "run-1", "trashedAt": "2026-10-06T00:00:00Z"}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "delete",
        json!({"backupId": "bk-deleted", "deletedAt": "2026-10-07T00:00:00Z", "retentionRunId": "run-1"}),
        &now_iso,
        &mut head,
    );
    append_catalog_entry(
        &root,
        "unlock-verified",
        json!({"backupId": "bk-set", "userUnlockVerifiedAt": "2020-01-01T00:00:00Z"}),
        &now_iso,
        &mut head,
    );
    std::fs::create_dir_all(root.join("receipts")).unwrap();
    std::fs::write(root.join("receipts/bk-legacy.json"), dumps_compact(&legacy)).unwrap();
    now_iso
}

fn expected_case_response(case: &Case, ts: &str) -> (u16, String, &'static str, &'static str) {
    let all_backups = concat!(
        r#"{"backupId":"bk-trashed","ciphertextSha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","createdAt":"2026-10-04T00:00:01Z","creationVerified":false,"filename":"bk-trashed.age","objectDigest":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","policyId":"pol-a","size":4,"targetId":"managed-local","pinned":false,"ciphertextScrubbedAt":null,"scrubOk":null,"userUnlockVerifiedAt":null,"trashed":true,"deleted":false,"trashedAt":"2026-10-06T00:00:00Z"},"#,
        r#"{"backupId":"bk-broken","controlObjectDigest":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","createdAt":"2026-10-03T00:00:01Z","creationVerified":false,"filename":"bk-broken.age","objectSetDigest":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff","objects":[{"digest":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","role":"ciphertext","size":5}],"policyId":"pol-b","storageProtocol":"object-set-v1","targetId":"managed-local","pinned":false,"ciphertextScrubbedAt":null,"scrubOk":null,"userUnlockVerifiedAt":null,"trashed":false,"deleted":false},"#,
        r#"{"backupId":"bk-set","controlObjectDigest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","createdAt":"2026-10-02T00:00:01Z","creationVerified":false,"filename":"bk-set.age","objectSetDigest":"2c5aa22b02b870b064bf03c193facbf6d355631a2db9b049d8559ca3f6a81339","objects":[{"digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","role":"ciphertext","size":10},{"digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","role":"control","size":20}],"policyId":"pol-b","storageProtocol":"object-set-v1","targetId":"managed-local","pinned":false,"ciphertextScrubbedAt":"__TS__","scrubOk":false,"userUnlockVerifiedAt":"2020-01-01T00:00:00Z","trashed":false,"deleted":false},"#,
        r#"{"backupId":"bk-legacy","ciphertextSha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","createdAt":"2026-10-01T00:00:01Z","creationVerified":true,"filename":"bk-legacy.age","objectDigest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","policyId":"pol-a","size":10,"targetId":"managed-local","pinned":true,"ciphertextScrubbedAt":"__TS__","scrubOk":true,"userUnlockVerifiedAt":"__TS__","trashed":false,"deleted":false}"#,
    );
    let pol_a_backups = concat!(
        r#"{"backupId":"bk-trashed","ciphertextSha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","createdAt":"2026-10-04T00:00:01Z","creationVerified":false,"filename":"bk-trashed.age","objectDigest":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","policyId":"pol-a","size":4,"targetId":"managed-local","pinned":false,"ciphertextScrubbedAt":null,"scrubOk":null,"userUnlockVerifiedAt":null,"trashed":true,"deleted":false,"trashedAt":"2026-10-06T00:00:00Z"},"#,
        r#"{"backupId":"bk-legacy","ciphertextSha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","createdAt":"2026-10-01T00:00:01Z","creationVerified":true,"filename":"bk-legacy.age","objectDigest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","policyId":"pol-a","size":10,"targetId":"managed-local","pinned":true,"ciphertextScrubbedAt":"__TS__","scrubOk":true,"userUnlockVerifiedAt":"__TS__","trashed":false,"deleted":false}"#,
    );
    let suffix = concat!(
        r#"],"chainValid":true,"integrity":{"orphans":["legacy.dsibackup"],"missing":["bk-broken.age"]},"health":{"status":"error","backups":["#,
        r#"{"backupId":"bk-trashed","status":"warning","issues":["unlock-verification-missing"],"creationVerified":false,"ciphertextScrubbedAt":null,"userUnlockVerifiedAt":null},"#,
        r#"{"backupId":"bk-broken","status":"warning","issues":["unlock-verification-missing"],"creationVerified":false,"ciphertextScrubbedAt":null,"userUnlockVerifiedAt":null},"#,
        r#"{"backupId":"bk-set","status":"error","issues":["scrub-failed","unlock-verification-overdue"],"creationVerified":false,"ciphertextScrubbedAt":"__TS__","userUnlockVerifiedAt":"2020-01-01T00:00:00Z"},"#,
        r#"{"backupId":"bk-legacy","status":"ok","issues":[],"creationVerified":true,"ciphertextScrubbedAt":"__TS__","userUnlockVerifiedAt":"__TS__"}"#,
        r#"],"evaluatedAt":"<evaluatedAt>"},"targetKind":"filesystem"}"#,
    );
    let wrap = |backups: &str| format!(r#"{{"backups":[{backups}{suffix}"#).replace("__TS__", ts);
    match case.name {
        "get"
        | "get-policy-empty"
        | "get-target-explicit"
        | "get-target-empty"
        | "get-bare-target-name" => (200, wrap(all_backups), "", ""),
        "get-policy" => (200, wrap(pol_a_backups), "", ""),
        "get-policy-unknown" => (200, wrap(""), "", ""),
        "get-target-unknown" => (
            404,
            r#"{"error":"Backup target not found","code":"not_found"}"#.to_string(),
            "",
            "",
        ),
        "put-method-not-allowed" => (
            405,
            r#"{"detail":"Method Not Allowed"}"#.to_string(),
            "OPTIONS",
            "",
        ),
        "post-catch-all" => (
            404,
            r#"{"error":"Not found","code":"not_found"}"#.to_string(),
            "",
            "",
        ),
        "options-global" => (204, String::new(), "", "GET, POST, PATCH, DELETE, OPTIONS"),
        "no-token" => (
            401,
            r#"{"error":"Auth required","code":"unauthorized"}"#.to_string(),
            "",
            "",
        ),
        other => panic!("unexpected case: {other}"),
    }
}

const EMPTY_CATALOG_BODY: &str = r#"{"backups":[],"chainValid":true,"integrity":{"orphans":[],"missing":[]},"health":{"status":"ok","backups":[],"evaluatedAt":"<evaluatedAt>"},"targetKind":"filesystem"}"#;

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap_or_default()
}

#[tokio::test]
async fn backup_catalog_matches_the_oracle_and_creates_nothing() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.path().to_path_buf();
    let ts = seed_catalog(&root);
    let baseline = tree(&root);

    for case in CASES {
        let (want_status, want_body, want_allow, want_acam) = expected_case_response(case, &ts);
        let (status, body, allow, acam) = fixture.request(case.method, case.uri, case.token).await;
        assert_eq!(
            status.as_u16(),
            want_status,
            "{}: {}",
            case.name,
            body_text(&body)
        );
        assert_eq!(
            normalize(&body_text(&body)),
            normalize(&want_body),
            "{}: body",
            case.name
        );
        assert_eq!(
            allow.as_deref().unwrap_or(""),
            want_allow,
            "{}: allow",
            case.name
        );
        if case.method == "OPTIONS" {
            assert_eq!(
                acam.as_deref().unwrap_or(""),
                want_acam,
                "{}: access-control-allow-methods",
                case.name
            );
        }
    }

    // HEAD is answered by the native route without a body.
    let (status, body, _, _) = fixture
        .request("HEAD", "/api/workspace/backup-catalog", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());

    // A corrupt catalog is the documented 409 refusal, and the empty catalog
    // body is unchanged from the original.
    let catalog = root
        .join(".backups")
        .join("catalog")
        .join("catalog-v1.jsonl");
    let original = std::fs::read_to_string(&catalog).unwrap();
    std::fs::write(&catalog, format!("{original}{{not json}}\n")).unwrap();
    let (status, body, _, _) = fixture
        .request("GET", "/api/workspace/backup-catalog", true)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body_text(&body),
        r#"{"error":"Backup catalog is corrupt; rebuild it from receipts","code":"invalid_request"}"#
    );
    std::fs::write(&catalog, original).unwrap();

    assert_eq!(
        tree(&root),
        baseline,
        "reading the catalog changed the tree"
    );
}

#[tokio::test]
async fn backup_catalog_of_an_unused_workspace_is_empty_and_read_only() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.path().to_path_buf();
    assert!(!root.join(".backups").exists());

    let (status, body, _, _) = fixture
        .request("GET", "/api/workspace/backup-catalog", true)
        .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(
        !root.join(".backups").exists(),
        "the read-only route created the managed backup directory"
    );
    assert_eq!(normalize(&body_text(&body)), EMPTY_CATALOG_BODY);
}

/// Calling `GET /api/workspace/backup-catalog?targetId=fs-1` on an uninitialized
/// registered filesystem target fails closed with `409 invalid_request`
/// (missing target identity marker) without writing `.backup-control`. Once the
/// identity marker is written, reading the registered target returns `200 OK`
/// with an empty filesystem catalog, still without modifying `.backup-control`.
#[tokio::test]
async fn backup_catalog_reads_registered_target_without_writing_the_control_store() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.path().to_path_buf();

    let target = root.join("external-target");
    std::fs::create_dir_all(&target).unwrap();
    let control_dir = root.join(".backup-control");
    std::fs::create_dir_all(&control_dir).unwrap();
    let control_file = control_dir.join("control.sqlite3");
    let target_nonce = "nonce-fs-1-seeded";
    let record = json!({
        "targetId": "fs-1",
        "kind": "filesystem",
        "path": target.to_str().expect("utf-8"),
        "label": "external disk",
        "targetNonce": target_nonce,
        "topologyGeneration": 1,
    });
    {
        let conn = Connection::open(&control_file).expect("open control db");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS control_targets (
                target_id TEXT PRIMARY KEY,
                generation INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO control_targets(target_id, generation, payload_json, updated_at) \
             VALUES ('fs-1', 1, ?1, '2026-10-01T00:00:00Z')",
            [serde_json::to_string(&record).unwrap()],
        )
        .expect("insert target");
    }
    assert!(control_file.is_file(), "the control store was not seeded");
    let before = tree(&control_dir);

    for uri in [
        "/api/workspace/backup-catalog?targetId=fs-1",
        "/api/workspace/backup-catalog?targetId=fs-1&policyId=pol-a",
    ] {
        let (status, body, _, _) = fixture.request("GET", uri, true).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}");
        let parsed: Value = serde_json::from_slice(&body).expect("json error");
        assert_eq!(parsed["code"], "invalid_request", "{uri}");
    }

    assert_eq!(
        tree(&control_dir),
        before,
        "checking an uninitialized registered target changed the control store"
    );

    let target_marker = root
        .join("external-target")
        .join(".deepseek-infra-backup-target.json");
    std::fs::write(
        &target_marker,
        serde_json::json!({
            "targetId": "fs-1",
            "targetNonce": record["targetNonce"],
        })
        .to_string(),
    )
    .unwrap();

    for uri in [
        "/api/workspace/backup-catalog?targetId=fs-1",
        "/api/workspace/backup-catalog?targetId=fs-1&policyId=pol-a",
    ] {
        let (status, body, _, _) = fixture.request("GET", uri, true).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let parsed: Value = serde_json::from_slice(&body).expect("json catalog");
        assert!(parsed.get("targetId").is_none(), "{uri}");
        assert_eq!(parsed["targetKind"], "filesystem", "{uri}");
        assert_eq!(parsed["chainValid"], true, "{uri}");
        assert_eq!(parsed["backups"], serde_json::json!([]), "{uri}");
    }

    assert_eq!(
        tree(&control_dir),
        before,
        "reading a registered target changed the control store"
    );
}

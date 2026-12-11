//! `GET /api/workspace/backup-transfer-budget` through the production router (S1).
//!
//! Seeds durable `qos_transfers` rows directly in SQLite — including an expired
//! lease and a completed background transfer — and pins the native router's
//! counters, `rebalanceBacklogBytes` sum, and read-only invariant (filtering
//! expired leases on read without mutating the control store).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use deepseek_gateway::create_production_app;
use rusqlite::Connection;
use tower::ServiceExt;

const TEST_TOKEN: &str = "transfer-budget-route-token";
const BUDGET_URI: &str = "/api/workspace/backup-transfer-budget";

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
        token: bool,
    ) -> (StatusCode, Vec<u8>, Option<String>, Option<String>) {
        let mut request = Request::builder()
            .method(method)
            .uri(BUDGET_URI)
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

fn seed_qos_transfers(root: &Path) {
    let control_dir = root.join(".backup-control");
    std::fs::create_dir_all(&control_dir).expect("control dir");
    let conn = Connection::open(control_dir.join("control.sqlite3")).expect("open control db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS qos_transfers (
            transfer_id TEXT PRIMARY KEY,
            owner_instance_id TEXT NOT NULL,
            traffic_class INTEGER NOT NULL,
            source_target_id TEXT,
            dest_target_id TEXT,
            estimated_bytes INTEGER NOT NULL DEFAULT 0,
            bytes_transferred INTEGER NOT NULL DEFAULT 0,
            lease_until REAL NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )
    .expect("schema");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix time")
        .as_secs_f64();
    let rows: &[(&str, i64, i64, i64, f64)] = &[
        ("t-p0", 0, 1000, 100, 3600.0),
        ("t-repair", 2, 500, 500, 3600.0),
        ("t-repair2", 3, 700, 200, 3600.0),
        ("t-bg", 5, 900, 100, 3600.0),
        ("t-bg2", 6, 400, 200, 3600.0),
        ("t-bg-done", 5, 10, 10, 3600.0),
        ("t-other", 9, 100, 0, 3600.0),
        ("t-expired", 0, 1000, 0, -120.0),
    ];
    for &(tid, cls, estimated, transferred, lease) in rows {
        conn.execute(
            "INSERT OR REPLACE INTO qos_transfers(transfer_id, owner_instance_id, traffic_class, \
             source_target_id, dest_target_id, estimated_bytes, bytes_transferred, lease_until, \
             updated_at) VALUES (?1, 'inst-1', ?2, NULL, NULL, ?3, ?4, ?5, '2026-11-09T00:00:00Z')",
            rusqlite::params![tid, cls, estimated, transferred, now + lease],
        )
        .expect("insert qos transfer");
    }
}

fn count_qos_transfers(root: &Path) -> u64 {
    let conn =
        Connection::open(root.join(".backup-control/control.sqlite3")).expect("open control db");
    conn.query_row("SELECT COUNT(*) FROM qos_transfers", [], |row| {
        row.get::<_, i64>(0)
    })
    .expect("count") as u64
}

struct Case {
    name: &'static str,
    method: &'static str,
    token: bool,
    expected_status: u16,
    expected_body: &'static str,
    expected_allow: &'static str,
    expected_acam: &'static str,
}

/// `GET`/`HEAD` are the route; `POST` is the catch-all 404; other verbs are 405.
const CASES: &[Case] = &[
    Case {
        name: "get",
        method: "GET",
        token: true,
        expected_status: 200,
        expected_body: concat!(
            r#"{"activeTransfersTotal":7,"activeRecoveryTransfers":1,"activeRepairTransfers":2,"#,
            r#""rebalanceBacklogBytes":1000,"backgroundThrottleActive":true,"#,
            r#""globalBytesPerSecond":209715200,"globalBandwidthBytesPerSec":209715200,"#,
            r#""reservedRecoveryBytesPerSecond":104857600,"reservedDrBandwidthBytesPerSec":104857600,"#,
            r#""repairReservedBytesPerSecond":104857600}"#
        ),
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "put-method-not-allowed",
        method: "PUT",
        token: true,
        expected_status: 405,
        expected_body: r#"{"detail":"Method Not Allowed"}"#,
        expected_allow: "OPTIONS",
        expected_acam: "",
    },
    Case {
        name: "post-catch-all",
        method: "POST",
        token: true,
        expected_status: 404,
        expected_body: r#"{"error":"Not found","code":"not_found"}"#,
        expected_allow: "",
        expected_acam: "",
    },
    Case {
        name: "delete-method-not-allowed",
        method: "DELETE",
        token: true,
        expected_status: 405,
        expected_body: r#"{"detail":"Method Not Allowed"}"#,
        expected_allow: "OPTIONS",
        expected_acam: "",
    },
    Case {
        name: "options-global",
        method: "OPTIONS",
        token: true,
        expected_status: 204,
        expected_body: "",
        expected_allow: "",
        expected_acam: "GET, POST, PATCH, DELETE, OPTIONS",
    },
    Case {
        name: "no-token",
        method: "GET",
        token: false,
        expected_status: 401,
        expected_body: r#"{"error":"Auth required","code":"unauthorized"}"#,
        expected_allow: "",
        expected_acam: "",
    },
];

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap_or_default()
}

#[tokio::test]
async fn transfer_budget_matches_the_oracle_without_deleting_expired_leases() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.path().to_path_buf();

    seed_qos_transfers(&root);
    assert_eq!(count_qos_transfers(&root), 8);

    for case in CASES {
        let (status, body, allow, acam) = fixture.request(case.method, case.token).await;
        assert_eq!(
            status.as_u16(),
            case.expected_status,
            "{}: {}",
            case.name,
            body_text(&body)
        );
        assert_eq!(body_text(&body), case.expected_body, "{}: body", case.name);
        assert_eq!(
            allow.as_deref().unwrap_or(""),
            case.expected_allow,
            "{}: allow",
            case.name
        );
        if case.method == "OPTIONS" {
            assert_eq!(
                acam.as_deref().unwrap_or(""),
                case.expected_acam,
                "{}: access-control-allow-methods",
                case.name
            );
        }
    }

    // HEAD is answered natively with empty body.
    let (status, body, _, _) = fixture.request("HEAD", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());

    // Confirm the native read filtered the expired lease without deleting it from SQLite.
    assert_eq!(
        count_qos_transfers(&root),
        8,
        "the native read deleted an expired lease from the control store"
    );
}

/// A workspace that has never recorded a transfer answers without creating the
/// control store, and gets the same body as an initialized store with no rows.
#[tokio::test]
async fn transfer_budget_answers_an_unused_workspace_without_creating_the_store() {
    let _lock = EnvLock::acquire();
    let fixture = Fixture::new();
    let root = fixture.path().to_path_buf();
    assert!(!root.join(".backup-control").exists());

    let (status, body, _, _) = fixture.request("GET", true).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        body_text(&body),
        concat!(
            r#"{"activeTransfersTotal":0,"activeRecoveryTransfers":0,"activeRepairTransfers":0,"#,
            r#""rebalanceBacklogBytes":0,"backgroundThrottleActive":false,"#,
            r#""globalBytesPerSecond":209715200,"globalBandwidthBytesPerSec":209715200,"#,
            r#""reservedRecoveryBytesPerSecond":104857600,"reservedDrBandwidthBytesPerSec":104857600,"#,
            r#""repairReservedBytesPerSecond":104857600}"#
        )
    );
    assert!(
        !root.join(".backup-control").exists(),
        "the read-only route created the control store"
    );
}

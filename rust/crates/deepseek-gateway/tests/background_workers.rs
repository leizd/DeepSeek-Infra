//! Integration tests for native gateway background workers & startup recovery loops.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use backup_crypto::age::x25519;
use deepseek_gateway::background_workers::{
    backup_worker_tick, reconcile_durable_recovery_leases, recover_scheduler_orphans,
    run_automation_scheduler_tick, run_cache_cleanup_once, set_recovery_keeper_running,
};
use deepseek_gateway::create_production_app;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_TOKEN: &str = "bg-workers-test-token";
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

#[test]
fn background_workers_refuse_default_python_mode() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_authoritative".into()),
    ]);
    assert!(!run_cache_cleanup_once(root.path()));
    assert_eq!(recover_scheduler_orphans(root.path()), 0);
    assert_eq!(
        reconcile_durable_recovery_leases(root.path(), None, 0, None)
            .unwrap_err()
            .code,
        "NATIVE_RESTORE_STAGING_WRITE_NOT_OWNED"
    );
    assert_eq!(
        run_automation_scheduler_tick(None).unwrap_err().code,
        "NATIVE_AUTOMATION_WRITE_NOT_OWNED"
    );
    assert_eq!(
        backup_worker_tick(root.path(), None, None)
            .unwrap_err()
            .code,
        "NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED"
    );
}

#[test]
fn cache_cleanup_and_scheduler_orphan_recovery_work_under_python_disabled() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".into()),
        ("SCHEDULER_ORPHAN_SECONDS", "60".into()),
    ]);

    // Missing queue.sqlite3 must return 0 without creating .request-queue or .scheduler.
    assert_eq!(recover_scheduler_orphans(root.path()), 0);
    assert!(!root.path().join(".request-queue").exists());
    assert!(!root.path().join(".scheduler").exists());

    // Create .file-cache and .search-cache entries: fresh survives, expired deleted.
    let fc = root.path().join(".file-cache");
    let sc = root.path().join(".search-cache");
    fs::create_dir_all(&fc).unwrap();
    fs::create_dir_all(&sc).unwrap();
    let old_json = fc.join("old.json");
    let old_src = fc.join("old.source");
    let fresh_json = fc.join("fresh.json");
    fs::write(&old_json, "{}").unwrap();
    fs::write(&old_src, "old-bytes").unwrap();
    fs::write(&fresh_json, "{}").unwrap();
    let old_time = SystemTime::now() - Duration::from_secs(20 * 86_400);
    fs::File::options()
        .write(true)
        .open(&old_json)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let old_search = sc.join("old_q.json");
    fs::write(&old_search, "{}").unwrap();
    fs::File::options()
        .write(true)
        .open(&old_search)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    assert!(run_cache_cleanup_once(root.path()));
    assert!(!old_json.exists());
    assert!(!old_src.exists());
    assert!(fresh_json.exists());
    assert!(!old_search.exists());

    // Populate .request-queue/queue.sqlite3 with 1 stale running row and 1 fresh queued row.
    let rq_dir = root.path().join(".request-queue");
    fs::create_dir_all(&rq_dir).unwrap();
    let conn = Connection::open(rq_dir.join("queue.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TABLE request_queue_items (
            queue_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            updated_at REAL NOT NULL
        );",
    )
    .unwrap();
    let now_f = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    conn.execute(
        "INSERT INTO request_queue_items (queue_id, kind, status, attempt_count, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params!["q_stale_1", "chat", "running", 2, now_f - 300.0],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO request_queue_items (queue_id, kind, status, attempt_count, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params!["q_fresh_2", "chat", "queued", 0, now_f],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_scheduler_orphans(root.path()), 1);
    let q_conn = Connection::open(rq_dir.join("queue.sqlite3")).unwrap();
    let stale_status: String = q_conn
        .query_row(
            "SELECT status FROM request_queue_items WHERE queue_id = 'q_stale_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let fresh_status: String = q_conn
        .query_row(
            "SELECT status FROM request_queue_items WHERE queue_id = 'q_fresh_2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_status, "failed");
    assert_eq!(fresh_status, "queued");

    let dlq_conn =
        Connection::open(root.path().join(".scheduler").join("scheduler.sqlite3")).unwrap();
    let reason: String = dlq_conn
        .query_row(
            "SELECT reason FROM scheduler_dead_letters WHERE key = 'q_stale_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason, "recovered_on_startup");
}

#[tokio::test]
async fn recovery_lease_keeper_renews_holds_and_updates_dr_status() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let static_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(static_root.path().join("ui")).unwrap();
    fs::write(static_root.path().join("ui/index.html"), "<main>ui</main>").unwrap();

    let target_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".backup-targets")).unwrap();
    let target_id = "target_fs_keep";
    let nonce = "a1b2c3d4e5f60708";
    fs::write(
        target_root
            .path()
            .join(".deepseek-infra-backup-target.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 3,
            "targetId": target_id,
            "targetNonce": nonce,
            "incarnationId": "inc_keep1",
            "targetGeneration": 0,
            "latestCommitHash": "0".repeat(64),
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.path()
            .join(".backup-targets")
            .join(format!("{target_id}.json")),
        serde_json::to_string_pretty(&json!({
            "targetId": target_id,
            "kind": "filesystem",
            "path": target_root.path().to_string_lossy(),
            "targetNonce": nonce,
            "drainState": "active",
        }))
        .unwrap(),
    )
    .unwrap();

    let hold_key = "holds/restore/rst_keep_1.json";
    let hold_path = target_root
        .path()
        .join("holds")
        .join("restore")
        .join("rst_keep_1.json");
    fs::create_dir_all(hold_path.parent().unwrap()).unwrap();
    fs::write(
        &hold_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 3,
            "holdKey": hold_key,
            "generation": 1,
            "expiresAt": "2026-11-28T11:00:00Z",
        }))
        .unwrap(),
    )
    .unwrap();

    let session_dir = root.path().join(".restore-staging").join("rst_keep_1");
    fs::create_dir_all(&session_dir).unwrap();
    let session_file = session_dir.join("remote-fetch.json");
    fs::write(
        &session_file,
        serde_json::to_string_pretty(&json!({
            "restoreId": "rst_keep_1",
            "targetId": target_id,
            "phase": "fetching",
            "holds": [{"holdKey": hold_key, "generation": 1}],
            "createdAt": "2026-11-28T10:00:00Z",
        }))
        .unwrap(),
    )
    .unwrap();

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".into()),
        ("AUTH_TOKEN", TEST_TOKEN.into()),
        ("AUTH_DISABLED", String::new()),
        ("AUTH_ALLOWED_HOSTS", String::new()),
    ]);

    let summary =
        reconcile_durable_recovery_leases(root.path(), Some(1_795_867_200), 0, Some(true)).unwrap();
    assert_eq!(summary["protected"], json!(1));
    assert_eq!(summary["renewed"], json!(1));
    assert_eq!(summary["failed"], json!(0));

    let hold_after: Value = serde_json::from_str(&fs::read_to_string(&hold_path).unwrap()).unwrap();
    assert_eq!(hold_after["generation"], json!(2));

    let app = create_production_app(static_root.path()).unwrap();
    let req = Request::builder()
        .method("GET")
        .uri("/api/workspace/disaster-recovery/status")
        .header("host", "127.0.0.1")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    let keeper = &body["recoveryLeases"];
    assert_eq!(keeper["keeperRunning"], json!(true));
    assert_eq!(keeper["renewedCount"], json!(1));
    assert_eq!(keeper["status"], json!("ok"));

    set_recovery_keeper_running(root.path(), false);
}

#[test]
fn backup_worker_tick_claims_and_executes_due_scheduled_policy_and_automation() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let identity = x25519::Identity::generate();
    let recipient = identity.to_public().to_string();

    fs::create_dir_all(root.path().join(".backup-targets")).unwrap();
    fs::create_dir_all(root.path().join(".backup-policies")).unwrap();
    fs::create_dir_all(root.path().join(".projects").join("proj_sched")).unwrap();
    fs::write(
        root.path()
            .join(".projects")
            .join("proj_sched")
            .join("project.json"),
        serde_json::to_string_pretty(&json!({
            "id": "proj_sched",
            "name": "Scheduled Project",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.path()
            .join(".projects")
            .join("proj_sched")
            .join("notes.md"),
        "scheduled backup content\n",
    )
    .unwrap();

    let target_id = "target_sched_fs";
    let nonce = "f1e2d3c4b5a69788";
    fs::write(
        target_root
            .path()
            .join(".deepseek-infra-backup-target.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 3,
            "targetId": target_id,
            "targetNonce": nonce,
            "incarnationId": "inc_sched1",
            "targetGeneration": 0,
            "latestCommitHash": "0".repeat(64),
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.path()
            .join(".backup-targets")
            .join(format!("{target_id}.json")),
        serde_json::to_string_pretty(&json!({
            "targetId": target_id,
            "kind": "filesystem",
            "path": target_root.path().to_string_lossy(),
            "targetNonce": nonce,
            "drainState": "active",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.path().join(".backup-policies").join("pol_sched.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "policyId": "pol_sched",
            "enabled": true,
            "targetId": target_id,
            "protection": {"recipients": [recipient]},
            "frontendMirror": {"mode": "excluded"},
            "scope": {"mode": "full", "projectIds": ["proj_sched"], "includeHistory": false, "includeExternalState": false},
            "retention": {"keepLast": 5},
            "schedule": {
                "cron": "* * * * *",
                "timezone": "UTC",
                "misfirePolicy": "run-once",
                "catchupWindowSeconds": 3600,
                "jitterSeconds": 0,
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::create_dir_all(root.path().join(".automation")).unwrap();
    fs::write(
        root.path().join(".automation").join("automations.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "automations": [{
                "automationId": "auto_int_1",
                "name": "Interval Test",
                "enabled": true,
                "trigger": {"type": "interval", "intervalSeconds": 60},
                "condition": {"type": "always"},
                "action": {"type": "save_item", "projectId": "proj_sched", "title": "auto item", "content": "ok"},
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".into()),
    ]);

    let auto_res = run_automation_scheduler_tick(Some(1_795_867_200_000)).unwrap();
    assert_eq!(auto_res["dueCount"], json!(1));
    assert_eq!(auto_res["runs"][0]["status"], json!("success"));

    let tick1 = backup_worker_tick(root.path(), Some("worker-test"), Some(1_795_867_200)).unwrap();
    assert_eq!(tick1["claimed"], json!(1));
    assert_eq!(tick1["executed"], json!(1));

    // Same minute slot is idempotent and must not claim a duplicate backup.
    let tick2 = backup_worker_tick(root.path(), Some("worker-test"), Some(1_795_867_210)).unwrap();
    assert_eq!(tick2["claimed"], json!(0));
    assert_eq!(tick2["executed"], json!(0));
}

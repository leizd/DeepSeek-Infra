//! Integration tests for native gateway background workers & startup recovery loops.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use deepseek_gateway::background_workers::{
    backup_worker_tick, reconcile_durable_recovery_leases, recover_scheduler_orphans,
    run_automation_scheduler_tick, run_cache_cleanup_once, set_recovery_keeper_running,
};
use deepseek_gateway::create_production_app;
use deepseek_policy::backup_unlock::ephemeral_identity;
use deepseek_policy::python_json::dumps_compact;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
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
    let (_, recipient) = ephemeral_identity();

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

fn hex_sha256(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let mut out = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn seed_registered_fs_target(
    workspace: &std::path::Path,
    dir: &std::path::Path,
    target_id: &str,
    failure_domain: &str,
    drain_state: &str,
) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join(".deepseek-infra-backup-target.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 3,
            "targetId": target_id,
            "targetNonce": format!("nonce_{target_id}"),
            "incarnationId": format!("inc_{target_id}"),
            "targetGeneration": 1,
            "latestCommitHash": "0000000000000000000000000000000000000000000000000000000000000000",
        }))
        .unwrap(),
    )
    .unwrap();
    let targets_dir = workspace.join(".backup-targets");
    fs::create_dir_all(&targets_dir).unwrap();
    let target_doc = json!({
        "targetId": target_id,
        "kind": "filesystem",
        "path": dir.to_string_lossy(),
        "targetNonce": format!("nonce_{target_id}"),
        "failureDomain": failure_domain,
        "drainState": drain_state,
    });
    fs::write(
        targets_dir.join(format!("{target_id}.json")),
        serde_json::to_vec(&target_doc).unwrap(),
    )
    .unwrap();

    let ctrl_dir = workspace.join(".backup-control");
    fs::create_dir_all(&ctrl_dir).unwrap();
    let conn = Connection::open(ctrl_dir.join("control.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS control_targets (
            target_id TEXT PRIMARY KEY,
            generation INTEGER NOT NULL,
            payload_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO control_targets(target_id, generation, payload_json, updated_at)
         VALUES (?1, 1, ?2, '2026-11-01T00:00:00Z')",
        rusqlite::params![target_id, serde_json::to_string(&target_doc).unwrap()],
    )
    .unwrap();
}

fn seed_dr_evidence_schema(workspace: &std::path::Path) -> Connection {
    let dr_dir = workspace.join(".backup-dr");
    fs::create_dir_all(&dr_dir).unwrap();
    let conn = Connection::open(dr_dir.join("evidence.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS logical_recovery_points (
            logical_id TEXT PRIMARY KEY,
            policy_id TEXT NOT NULL,
            backup_id TEXT NOT NULL,
            object_set_digest TEXT,
            committed_at TEXT NOT NULL,
            snapshot_kind TEXT NOT NULL DEFAULT 'full',
            retained INTEGER NOT NULL DEFAULT 1,
            retired_at TEXT,
            metadata_json TEXT
        );
        CREATE TABLE IF NOT EXISTS recovery_point_copies (
            target_id TEXT NOT NULL,
            policy_id TEXT NOT NULL,
            backup_id TEXT NOT NULL,
            logical_id TEXT NOT NULL,
            object_set_digest TEXT,
            committed_at TEXT NOT NULL,
            recoverable INTEGER NOT NULL DEFAULT 0,
            role TEXT NOT NULL DEFAULT 'primary',
            mode TEXT NOT NULL DEFAULT 'required',
            state TEXT NOT NULL DEFAULT 'healthy',
            last_verified_at TEXT,
            last_scrub_at TEXT,
            last_drill_at TEXT,
            last_repair_at TEXT,
            last_failure TEXT,
            verified_at TEXT,
            metadata_json TEXT,
            PRIMARY KEY (target_id, policy_id, backup_id)
        );",
    )
    .unwrap();
    conn
}

fn seed_formal_copy_on_target(
    target_dir: &std::path::Path,
    target_id: &str,
    policy_id: &str,
    backup_id: &str,
    blobs: &[(&str, &[u8])],
) -> String {
    let mut obj_entries = Vec::new();
    for (digest, content) in blobs {
        let prefix = &digest[..2];
        let obj_path = target_dir
            .join("objects")
            .join("sha256")
            .join(prefix)
            .join(format!("{digest}.age"));
        fs::create_dir_all(obj_path.parent().unwrap()).unwrap();
        fs::write(&obj_path, content).unwrap();
        obj_entries.push(json!({
            "digest": digest,
            "size": content.len(),
            "path": format!("objects/sha256/{prefix}/{digest}.age"),
        }));
    }
    let mut inv: Vec<(&str, usize)> = blobs.iter().map(|(d, c)| (*d, c.len())).collect();
    inv.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
    let mut commitment = String::new();
    for (digest, size) in &inv {
        use std::fmt::Write as _;
        let _ = writeln!(commitment, "{digest}:{size}");
    }
    let osd = hex_sha256(commitment.as_bytes());
    let control_digest = inv.first().map(|(d, _)| *d).unwrap_or("");
    let receipt = json!({
        "schemaVersion": 1,
        "backupId": backup_id,
        "policyId": policy_id,
        "targetId": target_id,
        "storageProtocol": "object-set-v1",
        "objectSetDigest": osd,
        "controlObjectDigest": control_digest,
        "objects": obj_entries,
    });
    let receipt_bytes = serde_json::to_vec_pretty(&receipt).unwrap();
    let receipt_digest = hex_sha256(&receipt_bytes);
    fs::create_dir_all(target_dir.join("receipts")).unwrap();
    fs::write(
        target_dir
            .join("receipts")
            .join(format!("{backup_id}.json")),
        &receipt_bytes,
    )
    .unwrap();

    let mut commit_map = Map::new();
    commit_map.insert("schemaVersion".into(), json!(1));
    commit_map.insert("policyId".into(), json!(policy_id));
    commit_map.insert("backupId".into(), json!(backup_id));
    commit_map.insert("targetId".into(), json!(target_id));
    commit_map.insert("receiptDigest".into(), json!(receipt_digest));
    commit_map.insert("objectSetDigest".into(), json!(&osd));
    commit_map.insert("committedAt".into(), json!("2026-11-01T00:00:00Z"));
    let commit_hash = hex_sha256(dumps_compact(&Value::Object(commit_map.clone())).as_bytes());
    commit_map.insert("commitHash".into(), json!(commit_hash));
    let commits_dir = target_dir.join("commits").join(policy_id);
    fs::create_dir_all(&commits_dir).unwrap();
    fs::write(
        commits_dir.join(format!("{backup_id}.json")),
        serde_json::to_vec_pretty(&Value::Object(commit_map)).unwrap(),
    )
    .unwrap();

    let cat_dir = target_dir.join("catalog");
    fs::create_dir_all(&cat_dir).unwrap();
    let cat_line = format!(
        "{}\n",
        serde_json::to_string(&json!({"type": "receipt", "payload": receipt})).unwrap()
    );
    let cat_path = cat_dir.join("catalog-v1.jsonl");
    let mut existing = fs::read_to_string(&cat_path).unwrap_or_default();
    existing.push_str(&cat_line);
    fs::write(cat_path, existing).unwrap();
    osd
}

#[test]
fn backup_worker_tick_enforces_retirement_safety_and_hold_guards() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    let target_a_dir = ext.path().join("target_a");
    let target_b_dir = ext.path().join("target_b");
    seed_registered_fs_target(root.path(), &target_a_dir, "target_a", "fd-a", "active");
    seed_registered_fs_target(root.path(), &target_b_dir, "target_b", "fd-b", "active");

    fs::create_dir_all(root.path().join(".backup-policies")).unwrap();
    fs::write(
        root.path().join(".backup-policies/pol_ret.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "policyId": "pol_ret",
            "enabled": false,
            "targetId": "target_a",
            "minCopies": 1,
        }))
        .unwrap(),
    )
    .unwrap();

    let d_shared = hex_sha256(b"shared-blob");
    let d_unique = hex_sha256(b"unique-blob");
    let d_solo = hex_sha256(b"solo-blob");
    let d_held = hex_sha256(b"held-blob");

    let osd_gc = seed_formal_copy_on_target(
        &target_a_dir,
        "target_a",
        "pol_ret",
        "bak_gc",
        &[(&d_shared, b"shared-blob"), (&d_unique, b"unique-blob")],
    );
    let osd_keep = seed_formal_copy_on_target(
        &target_a_dir,
        "target_a",
        "pol_ret",
        "bak_keep",
        &[(&d_shared, b"shared-blob")],
    );
    let osd_solo = seed_formal_copy_on_target(
        &target_a_dir,
        "target_a",
        "pol_ret",
        "bak_solo",
        &[(&d_solo, b"solo-blob")],
    );
    let osd_hold = seed_formal_copy_on_target(
        &target_a_dir,
        "target_a",
        "pol_ret",
        "bak_hold",
        &[(&d_held, b"held-blob")],
    );
    seed_formal_copy_on_target(
        &target_b_dir,
        "target_b",
        "pol_ret",
        "bak_gc",
        &[(&d_shared, b"shared-blob")],
    );
    seed_formal_copy_on_target(
        &target_b_dir,
        "target_b",
        "pol_ret",
        "bak_hold",
        &[(&d_held, b"held-blob")],
    );

    let dr_conn = seed_dr_evidence_schema(root.path());
    for (bid, osd) in [
        ("bak_gc", &osd_gc),
        ("bak_keep", &osd_keep),
        ("bak_solo", &osd_solo),
        ("bak_hold", &osd_hold),
    ] {
        dr_conn
            .execute(
                "INSERT INTO logical_recovery_points(logical_id, policy_id, backup_id, object_set_digest, committed_at)
                 VALUES (?1, 'pol_ret', ?2, ?3, '2026-11-01T00:00:00Z')",
                rusqlite::params![format!("lrp_{bid}"), bid, osd],
            )
            .unwrap();
    }
    for (tid, bid, osd, role) in [
        ("target_a", "bak_gc", &osd_gc, "primary"),
        ("target_b", "bak_gc", &osd_gc, "replica"),
        ("target_a", "bak_keep", &osd_keep, "primary"),
        ("target_a", "bak_solo", &osd_solo, "primary"),
        ("target_a", "bak_hold", &osd_hold, "primary"),
        ("target_b", "bak_hold", &osd_hold, "replica"),
    ] {
        dr_conn
            .execute(
                "INSERT INTO recovery_point_copies(target_id, policy_id, backup_id, logical_id, object_set_digest, committed_at, recoverable, role, mode, state)
                 VALUES (?1, 'pol_ret', ?2, ?3, ?4, '2026-11-01T00:00:00Z', 1, ?5, 'required', 'healthy')",
                rusqlite::params![tid, bid, format!("lrp_{bid}"), osd, role],
            )
            .unwrap();
    }
    drop(dr_conn);

    // Seed an active hold protecting `bak_hold` on `target_a`.
    let holds_dir = root.path().join(".backup-replication/holds");
    fs::create_dir_all(&holds_dir).unwrap();
    fs::write(
        holds_dir.join("hold_1.json"),
        serde_json::to_vec(&json!({
            "holdId": "hold_1",
            "targetId": "target_a",
            "backupId": "bak_hold",
            "expiresAt": "2099-01-01T00:00:00Z",
        }))
        .unwrap(),
    )
    .unwrap();

    // Seed three retirement jobs covering topology-reject, hold-reject, and shared-blob GC.
    let ret_dir = root.path().join(".backup-retirements");
    fs::create_dir_all(&ret_dir).unwrap();
    let ret_conn = Connection::open(ret_dir.join("retirements.sqlite3")).unwrap();
    ret_conn
        .execute_batch(
            "CREATE TABLE copy_retirement_jobs (
                job_id TEXT PRIMARY KEY,
                policy_id TEXT NOT NULL,
                backup_id TEXT NOT NULL,
                target_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                error TEXT,
                reason TEXT,
                bytes_reclaimed INTEGER NOT NULL DEFAULT 0,
                sim_metadata TEXT NOT NULL DEFAULT '{}'
            );
            INSERT INTO copy_retirement_jobs VALUES
                ('ret_solo', 'pol_ret', 'bak_solo', 'target_a', 'requested', '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z', NULL, 'test', 0, '{}'),
                ('ret_hold', 'pol_ret', 'bak_hold', 'target_a', 'requested', '2026-11-01T00:00:01Z', '2026-11-01T00:00:01Z', NULL, 'test', 0, '{}'),
                ('ret_gc',   'pol_ret', 'bak_gc',   'target_a', 'requested', '2026-11-01T00:00:02Z', '2026-11-01T00:00:02Z', NULL, 'test', 0, '{}');",
        )
        .unwrap();
    drop(ret_conn);

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".into()),
    ]);

    let tick = backup_worker_tick(root.path(), Some("worker-test"), Some(1_795_867_200)).unwrap();
    assert_eq!(tick["retirementsProcessed"], json!(3));

    let ret_check = Connection::open(ret_dir.join("retirements.sqlite3")).unwrap();
    let phase_of = |jid: &str| -> (String, Option<String>) {
        ret_check
            .query_row(
                "SELECT phase, error FROM copy_retirement_jobs WHERE job_id = ?1",
                [jid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    let (solo_phase, solo_err) = phase_of("ret_solo");
    assert_eq!(solo_phase, "rejected");
    assert!(
        solo_err
            .unwrap_or_default()
            .contains("topology-safety-constraint")
    );

    let (hold_phase, hold_err) = phase_of("ret_hold");
    assert_eq!(hold_phase, "rejected");
    assert!(
        hold_err
            .unwrap_or_default()
            .contains("copy-protected-by-hold")
    );

    let (gc_phase, _) = phase_of("ret_gc");
    assert_eq!(gc_phase, "reclaimed");

    let shared_path = target_a_dir
        .join("objects/sha256")
        .join(&d_shared[..2])
        .join(format!("{d_shared}.age"));
    let unique_path = target_a_dir
        .join("objects/sha256")
        .join(&d_unique[..2])
        .join(format!("{d_unique}.age"));
    assert!(
        shared_path.is_file(),
        "shared blob referenced by bak_keep must remain"
    );
    assert!(
        !unique_path.is_file(),
        "unreferenced unique blob must be reclaimed"
    );
    assert!(
        target_a_dir
            .join("retirements/pol_ret/bak_gc.json")
            .is_file()
    );
    assert!(target_a_dir.join("receipts/bak_gc.json").is_file());
    assert!(target_a_dir.join("commits/pol_ret/bak_gc.json").is_file());

    let dr_check = Connection::open(root.path().join(".backup-dr/evidence.sqlite3")).unwrap();
    let (rec, st): (i64, String) = dr_check
        .query_row(
            "SELECT recoverable, state FROM recovery_point_copies WHERE target_id = 'target_a' AND backup_id = 'bak_gc'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rec, 0);
    assert_eq!(st, "retired");
}

#[test]
fn backup_worker_tick_advances_drains_retirements_and_capacity_sampling() {
    let _lock = EnvLock::acquire();
    let root = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    let src_dir = ext.path().join("drain_src");
    let dst_dir = ext.path().join("drain_dst");
    seed_registered_fs_target(root.path(), &src_dir, "drain_src", "fd-src", "draining");
    seed_registered_fs_target(root.path(), &dst_dir, "drain_dst", "fd-dst", "active");

    fs::create_dir_all(root.path().join(".backup-policies")).unwrap();
    fs::write(
        root.path().join(".backup-policies/pol_drain.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "policyId": "pol_drain",
            "enabled": false,
            "targetId": "drain_src",
            "minCopies": 1,
        }))
        .unwrap(),
    )
    .unwrap();

    let d_obj = hex_sha256(b"evacuate-me-blob");
    let osd = seed_formal_copy_on_target(
        &src_dir,
        "drain_src",
        "pol_drain",
        "bak_drain_1",
        &[(&d_obj, b"evacuate-me-blob")],
    );

    let dr_conn = seed_dr_evidence_schema(root.path());
    dr_conn
        .execute(
            "INSERT INTO logical_recovery_points(logical_id, policy_id, backup_id, object_set_digest, committed_at)
             VALUES ('lrp_drain_1', 'pol_drain', 'bak_drain_1', ?1, '2026-11-01T00:00:00Z')",
            [&osd],
        )
        .unwrap();
    dr_conn
        .execute(
            "INSERT INTO recovery_point_copies(target_id, policy_id, backup_id, logical_id, object_set_digest, committed_at, recoverable, role, mode, state)
             VALUES ('drain_src', 'pol_drain', 'bak_drain_1', 'lrp_drain_1', ?1, '2026-11-01T00:00:00Z', 1, 'primary', 'required', 'healthy')",
            [&osd],
        )
        .unwrap();
    drop(dr_conn);

    let drain_dir = root.path().join(".backup-drains");
    fs::create_dir_all(&drain_dir).unwrap();
    let drain_conn = Connection::open(drain_dir.join("drains.sqlite3")).unwrap();
    drain_conn
        .execute_batch(
            "CREATE TABLE target_drain_jobs (
                drain_id TEXT PRIMARY KEY,
                target_id TEXT NOT NULL UNIQUE,
                phase TEXT NOT NULL,
                reason TEXT,
                started_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                protected_recovery_points INTEGER DEFAULT 0,
                remaining_required_copies INTEGER DEFAULT 0,
                active_rebalances INTEGER DEFAULT 0,
                bytes_remaining INTEGER DEFAULT 0,
                error TEXT
            );
            INSERT INTO target_drain_jobs VALUES
                ('drain_1', 'drain_src', 'draining', 'test-drain', '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z', 1, 1, 0, 16, NULL);",
        )
        .unwrap();
    drop(drain_conn);

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            root.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".into()),
    ]);

    let tick1 = backup_worker_tick(root.path(), Some("worker-test"), Some(1_795_867_200)).unwrap();
    assert!(tick1["drainsProcessed"].as_u64().unwrap_or(0) >= 1);
    assert!(tick1["retirementsProcessed"].as_u64().unwrap_or(0) >= 1);
    assert!(tick1["capacitySamplesRecorded"].as_u64().unwrap_or(0) >= 2);

    // Tick 2 observes 0 remaining live copies and 0 blockers on drain_src -> drained.
    let tick2 = backup_worker_tick(root.path(), Some("worker-test"), Some(1_795_867_260)).unwrap();
    assert!(tick2["drainsProcessed"].as_u64().unwrap_or(0) >= 1);

    let drain_check = Connection::open(drain_dir.join("drains.sqlite3")).unwrap();
    let phase: String = drain_check
        .query_row(
            "SELECT phase FROM target_drain_jobs WHERE target_id = 'drain_src'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(phase, "drained");

    let target_meta: Value = serde_json::from_slice(
        &fs::read(root.path().join(".backup-targets/drain_src.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(target_meta["drainState"], json!("drained"));

    let cap_conn =
        Connection::open(root.path().join(".resilience-capacity/capacity.sqlite3")).unwrap();
    let obs_count: i64 = cap_conn
        .query_row(
            "SELECT COUNT(*) FROM resilience_capacity_observations WHERE observation_digest != ''",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(obs_count >= 2);
}

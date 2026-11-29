//! Native background maintenance, recovery, automation, and backup worker loops.
//!
//! Replaces Python's `app.py` / `backup_worker.py` / `backup_recovery_keeper.py` /
//! `infra/gateway/scheduler.py` (`recover_orphans`) / `infra/automation/scheduler.py`
//! daemons under `DEEPSEEK_RUNTIME_MODE=python_disabled`:
//! - `run_cache_cleanup_once`: periodic & startup `.file-cache` + `.search-cache` pruning
//! - `recover_scheduler_orphans`: `.request-queue/queue.sqlite3` orphan reconciliation -> DLQ
//! - `reconcile_durable_recovery_leases`: `.restore-staging/*/remote-fetch.json` hold renewal
//!   & `.backup-dr/lease-keeper-health.json` persistence
//! - `run_automation_scheduler_tick`: due `.automation/automations.json` execution
//! - `backup_worker_tick`: `.backup-scheduler/scheduler.db` reclaim/slot claim/execute,
//!   scheduled DR drills, and autonomous resilience queue progression

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::backup_retention::chrono::{
    DateTime, Datelike, Duration as ChronoDuration, TimeZone, Timelike, Utc,
};
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::file_upload::cleanup_file_cache;
use deepseek_policy::python_json::{dumps_compact, value_str};
use deepseek_policy::search::cleanup_search_cache;
use deepseek_policy::tzif::load_iana_timezone;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::automation_root_routes::run_due_tick;
use crate::automation_run_routes::cron_field_matches;
use crate::backup_catalog_routes::{open_readonly_sqlite, utc_iso_from_unix};
use crate::backup_dr_drill_exec_routes::execute_scheduled_drill_for_policy;
use crate::backup_dr_slo_routes::{now_unix_secs, parse_dr_time};
use crate::backup_policy_run_routes::{
    ClaimedManualRun, claim_scheduled_slot_run, execute_claimed_policy_run, extract_retry_budget,
    mark_blocked_outcome, open_scheduler_db, require_run_write_authority, unix_secs_plus,
    utc_iso_from_unix_secs,
};
use crate::backup_target_store::{TargetStore, block_on_s3, open_target_store};
use crate::resilience_action_exec::execute_autonomous_action_db;
use crate::resilience_advisory_routes::list_policies_readonly;
use crate::route_support;

const DEFAULT_CACHE_CLEANUP_SECS: u64 = 6 * 60 * 60;
const DEFAULT_KEEPER_TICK_SECS: u64 = 300;
const DEFAULT_KEEPER_RENEW_SECS: i64 = 900;
const DEFAULT_AUTOMATION_TICK_SECS: u64 = 60;
const DEFAULT_BACKUP_TICK_SECS: u64 = 30;
const DEFAULT_HOLD_TTL_SECS: i64 = 6 * 3600;
const RECOVERY_REQUIRED_TTL_SECS: i64 = 24 * 3600;
const DLQ_TABLE: &str = "scheduler_dead_letters";

const LEASE_KEEPER_TERMINAL_PHASES: &[&str] = &["complete", "aborted", "rolled-back", "failed"];

fn env_u64_clamped(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn env_i64_clamped(name: &str, default: i64, min: i64, max: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn env_bool_default(name: &str, default: bool) -> bool {
    let Ok(raw) = std::env::var(name) else {
        return default;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn instance_id() -> String {
    if let Ok(raw) = std::env::var("DEEPSEEK_BACKUP_INSTANCE_ID") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("local-{}", std::process::id())
}

// --- 1. Cache Cleanup Loop --------------------------------------------------

/// Run `.file-cache` and `.search-cache` pruning once under `python_disabled`.
pub fn run_cache_cleanup_once(root: &Path) -> bool {
    if !crate::python_is_de_authorised() {
        return false;
    }
    cleanup_file_cache(root);
    let now_epoch = now_unix_secs() as i64;
    cleanup_search_cache(root, now_epoch);
    true
}

// --- 2. Gateway Scheduler Orphan Recovery -----------------------------------

/// Mark stale `running`/`queued`/`created` request queue items as failed and record
/// dead letters in `.scheduler/scheduler.sqlite3`. Returns recovered count.
pub fn recover_scheduler_orphans(root: &Path) -> usize {
    if !crate::python_is_de_authorised() {
        return 0;
    }
    let queue_db = root.join(".request-queue").join("queue.sqlite3");
    if !queue_db.is_file() {
        return 0;
    }
    let orphan_seconds = env_i64_clamped("SCHEDULER_ORPHAN_SECONDS", 900, 30, 86_400).max(1);
    let now_float = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let cutoff = now_float - (orphan_seconds as f64);

    let Ok(conn) = Connection::open(&queue_db) else {
        return 0;
    };
    let _ = conn.busy_timeout(Duration::from_secs(10));
    let mut orphans: Vec<(String, String, i64)> = Vec::new();
    let query_res = conn
        .prepare(
            "SELECT queue_id, kind, attempt_count FROM request_queue_items
             WHERE status IN ('running', 'queued', 'created') AND updated_at < ?1",
        )
        .and_then(|mut stmt| {
            let mapped = stmt.query_map([cutoff], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1).unwrap_or_else(|_| "request".into()),
                    row.get::<_, i64>(2).unwrap_or(0),
                ))
            })?;
            Ok(mapped.flatten().collect::<Vec<_>>())
        });
    if let Ok(found) = query_res {
        orphans = found;
    }
    if orphans.is_empty() {
        return 0;
    }
    for (queue_id, _, _) in &orphans {
        let _ = conn.execute(
            "UPDATE request_queue_items SET status='failed', last_error='recovered_on_startup', updated_at=?1 WHERE queue_id=?2",
            params![now_float, queue_id],
        );
    }
    drop(conn);

    if env_bool_default("SCHEDULER_DLQ_ENABLED", true) {
        let max_rows = env_i64_clamped("SCHEDULER_DLQ_MAX_ROWS", 500, 10, 100_000);
        let sched_dir = root.join(".scheduler");
        if fs::create_dir_all(&sched_dir).is_ok() {
            if let Ok(dlq_conn) = Connection::open(sched_dir.join("scheduler.sqlite3")) {
                let _ = dlq_conn.busy_timeout(Duration::from_secs(10));
                let create_sql = format!(
                    "CREATE TABLE IF NOT EXISTS {DLQ_TABLE} (
                        id TEXT PRIMARY KEY,
                        kind TEXT NOT NULL,
                        key TEXT NOT NULL DEFAULT '',
                        reason TEXT NOT NULL,
                        attempts INTEGER NOT NULL DEFAULT 0,
                        priority INTEGER NOT NULL DEFAULT 0,
                        created_at REAL NOT NULL,
                        detail TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_{DLQ_TABLE}_created ON {DLQ_TABLE}(created_at);"
                );
                if dlq_conn.execute_batch(&create_sql).is_ok() {
                    for (queue_id, kind, attempts) in &orphans {
                        let id = SystemEntropy
                            .new_id()
                            .unwrap_or_else(|_| format!("{:032x}", now_float.to_bits() as u128));
                        let k = if kind.is_empty() {
                            "request"
                        } else {
                            kind.as_str()
                        };
                        let _ = dlq_conn.execute(
                            &format!("INSERT INTO {DLQ_TABLE} (id, kind, key, reason, attempts, priority, created_at, detail) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, '')"),
                            params![id, k, queue_id, "recovered_on_startup", attempts, now_float],
                        );
                    }
                    let _ = dlq_conn.execute(
                        &format!("DELETE FROM {DLQ_TABLE} WHERE id NOT IN (SELECT id FROM {DLQ_TABLE} ORDER BY created_at DESC LIMIT ?1)"),
                        params![max_rows],
                    );
                }
            }
        }
    }
    orphans.len()
}

// --- 3. Recovery Lease Keeper -----------------------------------------------

fn is_protected_recovery_phase(phase: &str) -> bool {
    !phase.is_empty() && !LEASE_KEEPER_TERMINAL_PHASES.contains(&phase)
}

fn session_has_remote_hold(session: &Map<String, Value>) -> bool {
    session
        .get("holds")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || session
            .get("holdKeys")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || session.get("holdKey").is_some_and(python_truthy)
}

fn lock_session_file(path: &Path) -> Option<std::fs::File> {
    let lock_path = path.with_extension("lock");
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;
    Some(file)
}

fn renew_single_hold_object(
    store: &TargetStore,
    raw_key: &str,
    now_secs: i64,
    ttl_seconds: i64,
) -> Result<(String, Value, String), AppError> {
    let mut rel = raw_key.trim_start_matches('/').replace('\\', "/");
    if rel.is_empty() || rel.contains("..") {
        return Err(AppError::invalid_payload("Invalid recovery hold key"));
    }
    if rel.contains(':') {
        let Some(existing) = store.read_json(&rel)? else {
            return Err(AppError::not_found("Recovery hold lease is missing"));
        };
        let safe_key = rel.replace(':', "-");
        let mut migrated = existing.as_object().cloned().unwrap_or_default();
        migrated.insert("schemaVersion".into(), json!(3));
        let generation = migrated
            .get("generation")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        migrated.insert("generation".into(), json!(generation));
        let _ = store.put_json_if_absent(&safe_key, &Value::Object(migrated));
        let _ = store.delete_if_match(&rel, None);
        rel = safe_key;
    }
    let current = store
        .read_json(&rel)?
        .ok_or_else(|| AppError::not_found("Recovery hold lease is missing"))?;
    let meta = store
        .stat(&rel)?
        .filter(|m| !m.etag.is_empty())
        .ok_or_else(|| AppError::not_found("Recovery hold lease is missing"))?;
    let cur_obj = current
        .as_object()
        .ok_or_else(|| AppError::not_found("Recovery hold lease is missing"))?;
    let generation = cur_obj
        .get("generation")
        .and_then(Value::as_i64)
        .filter(|g| *g >= 0)
        .unwrap_or(0);
    let current_expiry = parse_dr_time(cur_obj.get("expiresAt")).unwrap_or(0);
    let next_expiry_secs = (now_secs + ttl_seconds).max(current_expiry.saturating_add(1));
    let renewed_at = utc_iso_from_unix(now_secs as u64);
    let expires_at = utc_iso_from_unix(next_expiry_secs as u64);
    let schema_ver = cur_obj
        .get("schemaVersion")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(3);

    let mut updated = cur_obj.clone();
    updated.insert("schemaVersion".into(), json!(schema_ver));
    updated.insert("generation".into(), json!(generation + 1));
    updated.insert("renewedAt".into(), json!(renewed_at));
    updated.insert("expiresAt".into(), json!(expires_at));
    let updated_val = Value::Object(updated.clone());
    let put_res = store
        .put_json_if_match(&rel, &updated_val, &meta.etag)
        .map_err(|_| AppError {
            message: "Recovery hold lease renewal conflict".to_string(),
            code: codes::INVALID_REQUEST,
            status: 409,
        })?;
    Ok((rel, updated_val, put_res.etag))
}

fn increment_telemetry(session: &mut Map<String, Value>, key: &str) {
    let mut tele = session
        .get("recoveryTelemetry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let prev = tele.get(key).and_then(Value::as_u64).unwrap_or(0);
    tele.insert(key.into(), json!(prev.saturating_add(1)));
    session.insert("recoveryTelemetry".into(), Value::Object(tele));
}

fn write_keeper_health(
    root: &Path,
    now_iso: &str,
    protected_jobs: usize,
    renewed_leases: usize,
    failed: &[Value],
    keeper_running: Option<bool>,
) {
    let path = root.join(".backup-dr").join("lease-keeper-health.json");
    let prev: Map<String, Value> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let prev_failures = prev
        .get("consecutiveFailures")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let prev_total_renewed = prev
        .get("totalRenewed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let prev_running = prev
        .get("keeperRunning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let running = keeper_running.unwrap_or(prev_running);

    let (consecutive_failures, last_failure, last_success_at) = if failed.is_empty() {
        (0u64, Value::Null, Value::String(now_iso.to_string()))
    } else {
        let first_err = failed
            .first()
            .and_then(|v| v.get("error").and_then(Value::as_str))
            .unwrap_or("renewal-failure");
        let clipped: String = first_err.chars().take(500).collect();
        (
            prev_failures.saturating_add(1),
            Value::String(clipped),
            prev.get("lastSuccessfulTickAt")
                .cloned()
                .unwrap_or(Value::Null),
        )
    };

    let payload = json!({
        "schemaVersion": 1,
        "lastTickAt": now_iso,
        "lastSuccessfulTickAt": last_success_at,
        "consecutiveFailures": consecutive_failures,
        "protectedJobs": protected_jobs,
        "renewedLeases": renewed_leases,
        "totalRenewed": prev_total_renewed.saturating_add(renewed_leases as u64),
        "lastFailure": last_failure,
        "keeperRunning": running,
        "updatedAt": utc_iso_from_unix(now_unix_secs()),
    });
    let _ = route_support::write_json_atomic(&path, &payload);
}

pub fn set_recovery_keeper_running(root: &Path, running: bool) {
    if !crate::may_write_native_store("backup_dr_ledger_store") {
        return;
    }
    let path = root.join(".backup-dr").join("lease-keeper-health.json");
    let mut obj: Map<String, Value> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            json!({
                "schemaVersion": 1,
                "lastTickAt": Value::Null,
                "lastSuccessfulTickAt": Value::Null,
                "consecutiveFailures": 0,
                "protectedJobs": 0,
                "renewedLeases": 0,
                "totalRenewed": 0,
                "lastFailure": Value::Null,
            })
            .as_object()
            .cloned()
            .unwrap_or_default()
        });
    obj.insert("keeperRunning".into(), Value::Bool(running));
    obj.insert(
        "updatedAt".into(),
        Value::String(utc_iso_from_unix(now_unix_secs())),
    );
    let _ = route_support::write_json_atomic(&path, &Value::Object(obj));
}

/// Reconcile and renew active remote holds across `.restore-staging/*/remote-fetch.json`.
pub fn reconcile_durable_recovery_leases(
    root: &Path,
    now_unix: Option<i64>,
    min_interval_secs: i64,
    mark_running: Option<bool>,
) -> Result<Value, AppError> {
    route_support::require_native_store(
        "restore_staging_store",
        "NATIVE_RESTORE_STAGING_WRITE_NOT_OWNED",
    )?;
    route_support::require_native_store(
        "backup_dr_ledger_store",
        "NATIVE_BACKUP_DR_LEDGER_WRITE_NOT_OWNED",
    )?;

    let current_secs = now_unix.unwrap_or_else(|| now_unix_secs() as i64);
    let current_iso = utc_iso_from_unix(current_secs.max(0) as u64);
    let staging = root.join(".restore-staging");

    let mut scanned = 0usize;
    let mut protected: Vec<String> = Vec::new();
    let mut renewed: Vec<String> = Vec::new();
    let mut retained: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();

    if staging.is_dir() {
        let mut dirs: Vec<_> = fs::read_dir(&staging)
            .map_err(|_| route_support::unhandled_error())?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let rf_path = dir.join("remote-fetch.json");
            if !rf_path.is_file() {
                continue;
            }
            let Ok(text) = fs::read_to_string(&rf_path) else {
                continue;
            };
            let Ok(Value::Object(mut session)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            scanned += 1;
            let restore_id = session
                .get("restoreId")
                .filter(|v| python_truthy(v))
                .map(value_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    dir.file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string()
                });
            let mut phase = session
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !is_protected_recovery_phase(&phase) {
                skipped.push(restore_id);
                continue;
            }
            let target_id = session
                .get("targetId")
                .or_else(|| session.get("activeSourceTargetId"))
                .and_then(Value::as_str)
                .unwrap_or("managed-local")
                .to_string();
            if target_id == "managed-local" || target_id.starts_with("local") {
                skipped.push(restore_id);
                continue;
            }
            if !session_has_remote_hold(&session) {
                skipped.push(restore_id);
                continue;
            }

            let ttl_seconds = if phase == "recovery-required" {
                RECOVERY_REQUIRED_TTL_SECS
            } else {
                DEFAULT_HOLD_TTL_SECS
            };

            let _lock = lock_session_file(&rf_path);
            if let Ok(fresh_txt) = fs::read_to_string(&rf_path) {
                if let Ok(Value::Object(fresh_obj)) = serde_json::from_str::<Value>(&fresh_txt) {
                    session = fresh_obj;
                    phase = session
                        .get("phase")
                        .and_then(Value::as_str)
                        .unwrap_or(&phase)
                        .to_string();
                    if !is_protected_recovery_phase(&phase) || !session_has_remote_hold(&session) {
                        skipped.push(restore_id);
                        continue;
                    }
                }
            }
            protected.push(restore_id.clone());

            let renew_result: Result<bool, AppError> = (|| {
                let store = open_target_store(&target_id, false)?;
                let holds_arr = session
                    .get("holds")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !holds_arr.is_empty() {
                    let mut did_renew = false;
                    let mut updated_holds = Vec::with_capacity(holds_arr.len());
                    for entry in holds_arr {
                        if let Some(obj) = entry.as_object() {
                            if let Some(raw_key) = obj.get("holdKey").and_then(Value::as_str) {
                                let (new_key, renewed_hold, new_etag) = renew_single_hold_object(
                                    &store,
                                    raw_key,
                                    current_secs,
                                    ttl_seconds,
                                )?;
                                let mut merged = obj.clone();
                                merged.insert("holdKey".into(), Value::String(new_key));
                                if let Some(gen_val) = renewed_hold.get("generation") {
                                    merged.insert("generation".into(), gen_val.clone());
                                }
                                merged.insert("etag".into(), Value::String(new_etag));
                                if let Some(exp) = renewed_hold.get("expiresAt") {
                                    merged.insert("expiresAt".into(), exp.clone());
                                }
                                if let Some(ren) = renewed_hold.get("renewedAt") {
                                    merged.insert("renewedAt".into(), ren.clone());
                                }
                                updated_holds.push(Value::Object(merged));
                                did_renew = true;
                                continue;
                            }
                        }
                        updated_holds.push(entry);
                    }
                    if did_renew {
                        session.insert("holds".into(), Value::Array(updated_holds));
                        session.insert(
                            "lastHoldRenewedAt".into(),
                            Value::String(current_iso.clone()),
                        );
                    }
                    Ok(did_renew)
                } else {
                    let last_ts = parse_dr_time(session.get("lastHoldRenewedAt"))
                        .or_else(|| parse_dr_time(session.get("createdAt")));
                    if let Some(prev) = last_ts {
                        if current_secs - prev < min_interval_secs {
                            return Ok(false);
                        }
                    }
                    let mut keys: Vec<String> = session
                        .get("holdKeys")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|v| python_truthy(v))
                                .map(value_str)
                                .collect()
                        })
                        .unwrap_or_default();
                    if keys.is_empty() {
                        if let Some(hk) = session.get("holdKey").filter(|v| python_truthy(v)) {
                            keys.push(value_str(hk));
                        }
                    }
                    if keys.is_empty() {
                        return Ok(false);
                    }
                    let mut norm_keys = Vec::with_capacity(keys.len());
                    for k in &keys {
                        let (new_key, _, _) =
                            renew_single_hold_object(&store, k, current_secs, ttl_seconds)?;
                        norm_keys.push(new_key);
                    }
                    if norm_keys != keys {
                        session.insert(
                            "holdKeys".into(),
                            Value::Array(norm_keys.into_iter().map(Value::String).collect()),
                        );
                    }
                    session.insert(
                        "lastHoldRenewedAt".into(),
                        Value::String(current_iso.clone()),
                    );
                    Ok(true)
                }
            })();

            match renew_result {
                Ok(true) => {
                    increment_telemetry(&mut session, "holdRenewalSuccess");
                    session.insert("updatedAt".into(), Value::String(current_iso.clone()));
                    let _ = route_support::write_json_atomic(&rf_path, &Value::Object(session));
                    renewed.push(restore_id);
                }
                Ok(false) => {
                    retained.push(restore_id);
                }
                Err(err) => {
                    increment_telemetry(&mut session, "holdRenewalFailure");
                    session.insert("updatedAt".into(), Value::String(current_iso.clone()));
                    let _ = route_support::write_json_atomic(&rf_path, &Value::Object(session));
                    failed.push(json!({"restoreId": restore_id, "error": err.message}));
                }
            }
        }
    }

    write_keeper_health(
        root,
        &current_iso,
        protected.len(),
        renewed.len(),
        &failed,
        mark_running,
    );

    Ok(json!({
        "scanned": scanned,
        "renewed": renewed.len(),
        "retained": retained.len(),
        "protected": protected.len(),
        "skipped": skipped.len(),
        "failed": failed.len(),
        "details": {
            "renewed": renewed,
            "retained": retained,
            "protected": protected,
            "skipped": skipped,
            "failed": failed,
        },
    }))
}

// --- 4. Automation Scheduler ------------------------------------------------

/// Evaluate due scheduled/interval automations and run them via native runner.
pub fn run_automation_scheduler_tick(now_ms: Option<i64>) -> Result<Value, AppError> {
    run_due_tick(now_ms, None, false)
}

// --- 5. Embedded Backup Worker & Scheduler ----------------------------------

fn resolve_go_control_base() -> Option<String> {
    for key in ["GO_CONTROL_ADDR", "DEEPSEEK_GO_CONTROL_URL"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim().trim_end_matches('/').to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn fetch_go_policies_best_effort() -> Vec<Value> {
    let Some(base) = resolve_go_control_base() else {
        return Vec::new();
    };
    let url = format!("{base}/api/workspace/backup-policies");
    let token = std::env::var("AUTH_TOKEN").unwrap_or_default();
    let res: Option<Vec<Value>> = block_on_s3(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .ok()?;
        let mut req = client.get(&url).header("host", "127.0.0.1");
        if !token.trim().is_empty() {
            req = req.header("authorization", format!("Bearer {}", token.trim()));
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body_bytes = resp.bytes().await.ok()?;
        let val: Value = serde_json::from_slice(&body_bytes).ok()?;
        val.get("policies").and_then(Value::as_array).cloned()
    });
    res.unwrap_or_default()
}

pub(crate) fn list_enabled_backup_policies(root: &Path) -> Result<Vec<Value>, AppError> {
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for item in list_policies_readonly(root)? {
        if let Some(pid) = item.get("policyId").and_then(Value::as_str) {
            if !pid.is_empty() {
                by_id.insert(pid.to_string(), item);
            }
        }
    }
    for item in fetch_go_policies_best_effort() {
        if let Some(pid) = item.get("policyId").and_then(Value::as_str) {
            if !pid.is_empty() {
                by_id.insert(pid.to_string(), item);
            }
        }
    }
    Ok(by_id
        .into_values()
        .filter(|p| p.get("enabled").is_some_and(python_truthy))
        .collect())
}

struct DueCronSlot {
    slot_key: String,
    scheduled_for: String,
    local_date_time: String,
    timezone: String,
}

fn deterministic_jitter_secs(policy_id: &str, slot_key: &str, jitter_max: i64) -> i64 {
    if jitter_max <= 0 {
        return 0;
    }
    let mut hasher = Sha256::new();
    hasher.update(policy_id.as_bytes());
    hasher.update(b"|");
    hasher.update(slot_key.as_bytes());
    let digest = hasher.finalize();
    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as i64;
    num % (jitter_max + 1)
}

fn cron_matches_local_dt<Tz: TimeZone>(cron: &str, dt: &DateTime<Tz>) -> bool {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() != 5 {
        return false;
    }
    let weekday = dt.weekday().num_days_from_sunday() as i64;
    let fields = [
        (parts[0], dt.minute() as i64, 0i64, 59i64),
        (parts[1], dt.hour() as i64, 0, 23),
        (parts[3], dt.month() as i64, 1, 12),
    ];
    if !fields
        .into_iter()
        .all(|(f, v, lo, hi)| cron_field_matches(f, v, lo, hi))
    {
        return false;
    }
    let dom_restricted = parts[2].trim() != "*";
    let dow_restricted = parts[4].trim() != "*";
    let dom = cron_field_matches(parts[2], dt.day() as i64, 1, 31);
    let dow = cron_field_matches(parts[4], weekday, 0, 7);
    if dom_restricted && dow_restricted {
        dom || dow
    } else {
        dom && dow
    }
}

fn find_due_cron_slots(
    policy_id: &str,
    schedule: &Value,
    now_secs: i64,
    slot_prefix: &str,
    max_window_secs: i64,
) -> Option<DueCronSlot> {
    let cron = schedule
        .get("cron")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if cron.split_whitespace().count() != 5 {
        return None;
    }
    let zone_name = schedule
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UTC");
    let tz = load_iana_timezone(zone_name).ok()?;
    let jitter_max = schedule
        .get("jitterSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .clamp(0, 3600);
    let catchup = schedule
        .get("catchupWindowSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(86_400)
        .clamp(60, max_window_secs);
    let misfire = schedule
        .get("misfirePolicy")
        .and_then(Value::as_str)
        .unwrap_or("skip");
    let effective_window = if misfire == "skip" {
        catchup.min(300)
    } else {
        catchup
    };

    let current_minute_secs = now_secs - now_secs.rem_euclid(60);
    let earliest = (now_secs - effective_window).max(current_minute_secs - 86_400);
    let mut minute_ts = current_minute_secs;
    while minute_ts >= earliest {
        if let Some(utc_dt) = Utc.timestamp_opt(minute_ts, 0).single() {
            let local_dt = tz.to_local(utc_dt);
            if cron_matches_local_dt(cron, &local_dt) {
                let local_iso = local_dt.format("%Y-%m-%dT%H:%M").to_string();
                let base_key = format!("{local_iso}@{zone_name}");
                let jitter = deterministic_jitter_secs(policy_id, &base_key, jitter_max);
                let trigger_ts = minute_ts.saturating_add(jitter);
                if trigger_ts <= now_secs && trigger_ts >= earliest {
                    let slot_key = if slot_prefix.is_empty() {
                        base_key
                    } else {
                        format!("{slot_prefix}{base_key}")
                    };
                    return Some(DueCronSlot {
                        slot_key,
                        scheduled_for: utc_iso_from_unix_secs(trigger_ts),
                        local_date_time: local_iso,
                        timezone: zone_name.to_string(),
                    });
                }
            }
        }
        minute_ts = (utc_from_secs(minute_ts) - ChronoDuration::minutes(1)).timestamp();
    }
    None
}

fn utc_from_secs(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).single().unwrap_or_else(Utc::now)
}

fn slot_already_recorded(conn: &Connection, policy_id: &str, slot_key: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM backup_schedule_slots WHERE policy_id = ?1 AND slot_key = ?2",
        params![policy_id, slot_key],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn run_autonomous_resilience_pending(root: &Path, inst: &str, limit: usize) -> usize {
    let journal = root.join(".resilience-journal").join("journal.sqlite3");
    if !journal.is_file() {
        return 0;
    }
    let Ok(Some(conn)) = open_readonly_sqlite(&journal) else {
        return 0;
    };
    let mut ids: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT action_id FROM resilience_actions WHERE state IN ('PENDING', 'ADMITTED') ORDER BY created_at ASC LIMIT ?1",
    ) {
        if let Ok(rows) = stmt.query_map([limit as i64], |r| r.get::<_, String>(0)) {
            ids = rows.flatten().collect();
        }
    }
    drop(conn);
    let mut processed = 0usize;
    for action_id in ids {
        if execute_autonomous_action_db(root, &action_id, inst, 120).is_ok() {
            processed += 1;
        }
    }
    processed
}

/// Run one full native backup worker & maintenance tick.
pub fn backup_worker_tick(
    root: &Path,
    inst_id: Option<&str>,
    now_unix: Option<i64>,
) -> Result<Value, AppError> {
    require_run_write_authority()?;
    let inst = inst_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(instance_id);
    let current = now_unix.unwrap_or_else(|| unix_secs_plus(0));
    let current_iso = utc_iso_from_unix_secs(current);
    let policies = list_enabled_backup_policies(root)?;
    let policy_map: BTreeMap<String, Value> = policies
        .iter()
        .filter_map(|p| {
            p.get("policyId")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), p.clone()))
        })
        .collect();

    let conn = open_scheduler_db(root)?;
    let mut to_execute: Vec<(Value, ClaimedManualRun)> = Vec::new();
    let mut reclaimed_count = 0usize;
    let mut retry_count = 0usize;

    // 1. Reclaim expired active runs -> retry if within retry budget.
    let mut expired_rows: Vec<(String, String, String, i64, String)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT run_id, policy_id, schedule_slot, attempt, phase FROM backup_runs
         WHERE phase IN ('leased', 'snapshotting', 'encrypting', 'staging', 'publishing', 'pruning')
         AND lease_until IS NOT NULL AND lease_until < ?1",
    ) {
        if let Ok(rows) = stmt.query_map([&current_iso], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3).unwrap_or(1),
                r.get::<_, String>(4)?,
            ))
        }) {
            expired_rows = rows.flatten().collect();
        }
    }
    for (run_id, policy_id, slot, attempt, phase) in expired_rows {
        let updated = conn
            .execute(
                "UPDATE backup_runs SET phase = 'abandoned', error = 'lease-expired', updated_at = ?1 WHERE run_id = ?2 AND phase = ?3",
                params![current_iso, run_id, phase],
            )
            .unwrap_or(0);
        if updated == 0 {
            continue;
        }
        reclaimed_count += 1;
        if let Some(policy) = policy_map.get(&policy_id) {
            let (max_attempts, _) = extract_retry_budget(policy);
            if attempt < max_attempts {
                if let Some(claim) = claim_scheduled_slot_run(
                    root,
                    &policy_id,
                    &slot,
                    &current_iso,
                    &current_iso,
                    "UTC",
                    &inst,
                    attempt + 1,
                    "reclaimed-lease-expired",
                    false,
                )? {
                    to_execute.push((policy.clone(), claim));
                }
            }
        }
    }

    // 2. Reclaim due blocked-retryable runs.
    let mut blocked_rows: Vec<(String, String, String, i64)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT run_id, policy_id, schedule_slot, attempt FROM backup_runs
         WHERE phase = 'blocked-retryable' AND lease_until IS NOT NULL AND lease_until <= ?1",
    ) {
        if let Ok(rows) = stmt.query_map([&current_iso], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3).unwrap_or(1),
            ))
        }) {
            blocked_rows = rows.flatten().collect();
        }
    }
    for (run_id, policy_id, slot, attempt) in blocked_rows {
        let Some(policy) = policy_map.get(&policy_id) else {
            continue;
        };
        let (max_attempts, _) = extract_retry_budget(policy);
        if attempt >= max_attempts {
            let _ = conn.execute(
                "UPDATE backup_runs SET phase = 'blocked-terminal', updated_at = ?1 WHERE run_id = ?2",
                params![current_iso, run_id],
            );
            continue;
        }
        let updated = conn
            .execute(
                "UPDATE backup_runs SET phase = 'abandoned', error = 'retried', updated_at = ?1 WHERE run_id = ?2 AND phase = 'blocked-retryable'",
                params![current_iso, run_id],
            )
            .unwrap_or(0);
        if updated > 0 {
            retry_count += 1;
            if let Some(claim) = claim_scheduled_slot_run(
                root,
                &policy_id,
                &slot,
                &current_iso,
                &current_iso,
                "UTC",
                &inst,
                attempt + 1,
                "retry",
                false,
            )? {
                to_execute.push((policy.clone(), claim));
            }
        }
    }

    // 3. Claim due backup cron slots.
    let mut claimed_count = 0usize;
    for (policy_id, policy) in &policy_map {
        let Some(schedule) = policy.get("schedule") else {
            continue;
        };
        let Some(slot) = find_due_cron_slots(policy_id, schedule, current, "", 86_400) else {
            continue;
        };
        if slot_already_recorded(&conn, policy_id, &slot.slot_key) {
            continue;
        }
        if let Some(claim) = claim_scheduled_slot_run(
            root,
            policy_id,
            &slot.slot_key,
            &slot.scheduled_for,
            &slot.local_date_time,
            &slot.timezone,
            &inst,
            1,
            "scheduled",
            true,
        )? {
            claimed_count += 1;
            to_execute.push((policy.clone(), claim));
        }
    }

    // 4. Claim & run due recovery drill slots.
    let mut drills_executed = 0usize;
    let mut drill_claims: Vec<Value> = Vec::new();
    for (policy_id, policy) in &policy_map {
        let Some(drill) = policy.get("recoveryDrill").filter(|v| v.is_object()) else {
            continue;
        };
        if !drill.get("enabled").is_some_and(python_truthy) {
            continue;
        }
        let Some(slot) =
            find_due_cron_slots(policy_id, drill, current, "recovery-drill/", 7 * 86_400)
        else {
            continue;
        };
        if slot_already_recorded(&conn, policy_id, &slot.slot_key) {
            continue;
        }
        let drill_id = format!(
            "drill_{}",
            SystemEntropy
                .new_id()
                .unwrap_or_else(|_| "000000000000".into())
                .chars()
                .take(12)
                .collect::<String>()
        );
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO backup_schedule_slots
                 (policy_id, slot_key, scheduled_for, local_date_time, timezone, status, run_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'claimed', ?6, ?7)",
                params![
                    policy_id,
                    slot.slot_key,
                    slot.scheduled_for,
                    slot.local_date_time,
                    slot.timezone,
                    drill_id,
                    current_iso,
                ],
            )
            .unwrap_or(0);
        if inserted > 0 {
            drill_claims.push(policy.clone());
        }
    }
    drop(conn);

    // Execute claimed backup runs.
    let mut executed = 0usize;
    for (policy, claim) in to_execute {
        match execute_claimed_policy_run(root, &policy, &claim) {
            Ok(_) => executed += 1,
            Err(err) => {
                let target_id = policy
                    .get("primaryTargetId")
                    .or_else(|| policy.get("targetId"))
                    .and_then(Value::as_str)
                    .unwrap_or("managed-local");
                let _ = mark_blocked_outcome(
                    root,
                    &claim,
                    &policy,
                    target_id,
                    "scheduled-run-error",
                    &err.message,
                );
            }
        }
    }

    for drill_policy in drill_claims {
        if execute_scheduled_drill_for_policy(root, &drill_policy).is_ok() {
            drills_executed += 1;
        }
    }

    let _ = reconcile_durable_recovery_leases(root, Some(current), DEFAULT_KEEPER_RENEW_SECS, None);
    let maintenance_processed = run_autonomous_resilience_pending(root, &inst, 5);
    let drains_processed = crate::backup_drain_routes::process_pending_drains(root, 5);
    let retirements_processed = crate::backup_retirement_routes::process_pending_retirements(5);
    let capacity_samples_recorded = sample_fleet_capacity_tick(root, 10, Some(current));

    Ok(json!({
        "reclaimed": reclaimed_count,
        "retried": retry_count,
        "claimed": claimed_count,
        "executed": executed,
        "drillsExecuted": drills_executed,
        "maintenanceProcessed": maintenance_processed,
        "drainsProcessed": drains_processed,
        "retirementsProcessed": retirements_processed,
        "capacitySamplesRecorded": capacity_samples_recorded,
    }))
}

fn sha256_compact_digest(value: &Value) -> String {
    let encoded = dumps_compact(value);
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn ensure_capacity_observations_schema(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA busy_timeout=5000;
         CREATE TABLE IF NOT EXISTS resilience_capacity_observations (
             observation_key TEXT PRIMARY KEY,
             target_id TEXT NOT NULL,
             observed_at TEXT NOT NULL,
             used_bytes INTEGER NOT NULL,
             free_bytes INTEGER NOT NULL,
             total_bytes INTEGER NOT NULL,
             backup_bytes_written INTEGER NOT NULL DEFAULT 0,
             replication_bytes_in INTEGER NOT NULL DEFAULT 0,
             replication_bytes_out INTEGER NOT NULL DEFAULT 0,
             rebalance_bytes_in INTEGER NOT NULL DEFAULT 0,
             rebalance_bytes_out INTEGER NOT NULL DEFAULT 0,
             active_policies INTEGER NOT NULL DEFAULT 0,
             source TEXT NOT NULL DEFAULT 'manual',
             probe_source TEXT NOT NULL DEFAULT 'caller',
             target_incarnation TEXT NOT NULL DEFAULT '',
             capacity_revision TEXT NOT NULL DEFAULT '',
             provenance_json TEXT NOT NULL DEFAULT '{}',
             observation_digest TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_resilience_capacity_target_time
         ON resilience_capacity_observations(target_id, observed_at);",
    )
    .map_err(|_| route_support::unhandled_error())?;
    Ok(())
}

struct TargetCapacityIdentity {
    kind: String,
    provider: String,
    incarnation: String,
    quota_val: Value,
    identity_digest: String,
}

fn read_target_identity_for_capacity(
    target: &Value,
    target_id: &str,
) -> Option<TargetCapacityIdentity> {
    let kind = target
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("filesystem")
        .to_string();
    let provider = target
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&kind)
        .to_string();
    let quota_val = target.get("quotaBytes").cloned().unwrap_or(Value::Null);

    let (identity, head) = if kind == "filesystem" {
        let path_str = target.get("path").and_then(Value::as_str)?;
        let marker_path = Path::new(path_str).join(".deepseek-infra-backup-target.json");
        let raw = fs::read_to_string(&marker_path).ok()?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        (parsed.clone(), parsed)
    } else if kind == "s3" {
        let store = open_target_store(target_id, false).ok()?;
        let identity = store.read_json("control/identity.json").ok().flatten()?;
        let head = store
            .read_json("control/head.json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        (identity, head)
    } else {
        return None;
    };

    if identity.get("targetId").and_then(Value::as_str) != Some(target_id) {
        return None;
    }
    let incarnation = identity
        .get("incarnationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let target_gen = head
        .get("targetGeneration")
        .or_else(|| identity.get("targetGeneration"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let latest_commit = head
        .get("latestCommitHash")
        .or_else(|| identity.get("latestCommitHash"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("0000000000000000000000000000000000000000000000000000000000000000")
        .to_string();
    let identity_payload = json!({
        "targetId": target_id,
        "targetIncarnation": incarnation,
        "kind": kind,
        "provider": provider,
        "quotaBytes": quota_val,
        "targetGeneration": target_gen,
        "latestCommitHash": latest_commit,
    });
    let identity_digest = sha256_compact_digest(&identity_payload);
    Some(TargetCapacityIdentity {
        kind,
        provider,
        incarnation,
        quota_val,
        identity_digest,
    })
}

/// Probe registered backup targets and append durable capacity observations under `python_disabled`.
pub(crate) fn sample_fleet_capacity_tick(
    root: &Path,
    limit: usize,
    now_unix: Option<i64>,
) -> usize {
    if !crate::python_is_de_authorised() {
        return 0;
    }
    let Ok(targets) = crate::backup_catalog_routes::list_registered_targets() else {
        return 0;
    };
    if targets.is_empty() {
        return 0;
    }

    let control_conn = open_readonly_sqlite(&root.join(".backup-control").join("control.sqlite3"))
        .ok()
        .flatten();
    let dr_conn = open_readonly_sqlite(&root.join(".backup-dr").join("evidence.sqlite3"))
        .ok()
        .flatten();
    let policies = list_policies_readonly(root).unwrap_or_default();

    let cap_dir = root.join(".resilience-capacity");
    if fs::create_dir_all(&cap_dir).is_err() {
        return 0;
    }
    let Ok(cap_conn) = Connection::open(cap_dir.join("capacity.sqlite3")) else {
        return 0;
    };
    let _ = cap_conn.busy_timeout(Duration::from_secs(5));
    if ensure_capacity_observations_schema(&cap_conn).is_err() {
        return 0;
    }

    let mut recorded = 0usize;
    let fallback_ts = utc_iso_from_unix(
        u64::try_from(now_unix.unwrap_or_else(|| unix_secs_plus(0))).unwrap_or(0),
    );

    for target in targets.into_iter().take(limit.clamp(1, 50)) {
        let Some(tid) = target
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(probe) = crate::backup_capacity_routes::probe_target_capacity_with_probe(
            &target,
            tid,
            control_conn.as_ref(),
            dr_conn.as_ref(),
            true,
        ) else {
            continue;
        };
        let probe_source = probe
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if probe_source.is_empty() || probe_source == "unknown" {
            continue;
        }
        let (Some(total), Some(used), Some(free)) = (
            probe.get("totalBytes").and_then(Value::as_u64),
            probe.get("usedBytes").and_then(Value::as_u64),
            probe.get("freeBytes").and_then(Value::as_u64),
        ) else {
            continue;
        };
        if total == 0 || used > total || free > total || used.saturating_add(free) > total {
            continue;
        }
        let Some(TargetCapacityIdentity {
            kind,
            provider,
            incarnation,
            quota_val,
            identity_digest,
        }) = read_target_identity_for_capacity(&target, tid)
        else {
            continue;
        };

        let observed_at = now_unix
            .map(|ts| utc_iso_from_unix(u64::try_from(ts).unwrap_or(0)))
            .or_else(|| {
                probe
                    .get("observedAt")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| fallback_ts.clone());
        let source = format!("{}-probe", provider.trim().to_ascii_lowercase());
        let revision_binding = json!({
            "targetId": tid,
            "targetIncarnation": incarnation,
            "kind": kind,
            "provider": provider.trim().to_ascii_lowercase(),
            "quotaBytes": quota_val,
            "totalBytes": total,
            "probeSource": probe_source,
        });
        let capacity_revision = sha256_compact_digest(&revision_binding);
        let probe_digest = sha256_compact_digest(&probe);
        let provenance = json!({
            "source": source,
            "probeSource": probe_source,
            "targetIncarnation": incarnation,
            "capacityRevision": capacity_revision,
            "observedAt": observed_at,
            "identityDigest": identity_digest,
            "probeDigest": probe_digest,
            "flowCounterSource": "not-exposed-by-target-capacity-probe",
        });

        let active_policies = policies
            .iter()
            .filter(|p| {
                if !p.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                    return false;
                }
                let primary = p
                    .get("primaryTargetId")
                    .or_else(|| p.get("targetId"))
                    .and_then(Value::as_str)
                    .unwrap_or("managed-local");
                if primary == tid {
                    return true;
                }
                p.get("replication")
                    .and_then(|r| r.get("targets"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .any(|item| item.get("targetId").and_then(Value::as_str) == Some(tid))
                    })
                    .unwrap_or(false)
            })
            .count() as i64;

        let observation_key = format!("capacity:{tid}:{incarnation}:{observed_at}");
        let obs_payload = json!({
            "observationKey": observation_key,
            "targetId": tid,
            "observedAt": observed_at,
            "usedBytes": used,
            "freeBytes": free,
            "totalBytes": total,
            "backupBytesWritten": 0,
            "replicationBytesIn": 0,
            "replicationBytesOut": 0,
            "rebalanceBytesIn": 0,
            "rebalanceBytesOut": 0,
            "activePolicies": active_policies,
            "source": source,
            "probeSource": probe_source,
            "targetIncarnation": incarnation,
            "capacityRevision": capacity_revision,
            "provenance": provenance,
        });
        let obs_digest = sha256_compact_digest(&obs_payload);
        let provenance_json = dumps_compact(&provenance);
        let inserted = cap_conn
            .execute(
                "INSERT OR IGNORE INTO resilience_capacity_observations (
                    observation_key, target_id, observed_at, used_bytes, free_bytes, total_bytes,
                    backup_bytes_written, replication_bytes_in, replication_bytes_out,
                    rebalance_bytes_in, rebalance_bytes_out, active_policies,
                    source, probe_source, target_incarnation, capacity_revision,
                    provenance_json, observation_digest
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, 0, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    observation_key,
                    tid,
                    observed_at,
                    i64::try_from(used).unwrap_or(i64::MAX),
                    i64::try_from(free).unwrap_or(i64::MAX),
                    i64::try_from(total).unwrap_or(i64::MAX),
                    active_policies,
                    source,
                    probe_source,
                    incarnation,
                    capacity_revision,
                    provenance_json,
                    obs_digest,
                ],
            )
            .unwrap_or(0);
        if inserted > 0 {
            recorded += 1;
        }
    }
    recorded
}

// --- Process-Wide Background Worker Supervisor ------------------------------

pub struct BackgroundWorkersHandle {
    stop: Arc<AtomicBool>,
    root: std::path::PathBuf,
}

impl BackgroundWorkersHandle {
    pub fn shutdown(self) {
        self.stop.store(true, Ordering::Release);
        set_recovery_keeper_running(&self.root, false);
    }
}

/// Start native startup & periodic maintenance workers for `deepseek-gateway`.
/// Disabled cleanly in default mode (`DEEPSEEK_RUNTIME_MODE != python_disabled`)
/// or when `DEEPSEEK_GATEWAY_BACKGROUND_WORKERS=0`.
pub fn spawn_background_workers() -> Option<BackgroundWorkersHandle> {
    if !env_bool_default("DEEPSEEK_GATEWAY_BACKGROUND_WORKERS", true) {
        return None;
    }
    if !crate::python_is_de_authorised() {
        return None;
    }
    let root = crate::data_routes::workspace_root();
    let stop = Arc::new(AtomicBool::new(false));

    // Startup maintenance hooks (cache cleanup, scheduler orphan recovery, initial lease reconcile).
    run_cache_cleanup_once(&root);
    let recovered = recover_scheduler_orphans(&root);
    if recovered > 0 {
        tracing::info!("recovered {recovered} orphaned request-queue rows on startup");
    }
    if crate::may_write_native_store("restore_staging_store")
        && crate::may_write_native_store("backup_dr_ledger_store")
    {
        if let Err(err) = reconcile_durable_recovery_leases(&root, None, 0, Some(true)) {
            tracing::warn!(
                "recovery lease keeper startup reconcile skipped: {}",
                err.message
            );
            set_recovery_keeper_running(&root, true);
        }
    }

    // 1. Periodic cache cleanup loop.
    let cache_interval = env_u64_clamped(
        "CACHE_CLEANUP_INTERVAL_SECONDS",
        DEFAULT_CACHE_CLEANUP_SECS,
        60,
        86_400,
    );
    let stop_cache = Arc::clone(&stop);
    let root_cache = root.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(cache_interval));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if stop_cache.load(Ordering::Acquire) {
                break;
            }
            let r = root_cache.clone();
            let _ = tokio::task::spawn_blocking(move || run_cache_cleanup_once(&r)).await;
        }
    });

    // 2. Periodic recovery lease keeper loop.
    let keeper_interval = env_u64_clamped(
        "DEEPSEEK_RECOVERY_KEEPER_TICK_SECONDS",
        DEFAULT_KEEPER_TICK_SECS,
        15,
        3600,
    );
    let renew_min = env_i64_clamped(
        "DEEPSEEK_RECOVERY_KEEPER_RENEW_SECONDS",
        DEFAULT_KEEPER_RENEW_SECS,
        30,
        86_400,
    );
    let stop_keeper = Arc::clone(&stop);
    let root_keeper = root.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(keeper_interval));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if stop_keeper.load(Ordering::Acquire) {
                break;
            }
            let r = root_keeper.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = reconcile_durable_recovery_leases(&r, None, renew_min, Some(true));
            })
            .await;
        }
    });

    // 3. Periodic automation scheduler loop.
    let auto_interval = env_u64_clamped(
        "DEEPSEEK_AUTOMATION_TICK_SECONDS",
        DEFAULT_AUTOMATION_TICK_SECS,
        15,
        3600,
    );
    let stop_auto = Arc::clone(&stop);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(auto_interval));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if stop_auto.load(Ordering::Acquire) {
                break;
            }
            let _ = tokio::task::spawn_blocking(move || run_automation_scheduler_tick(None)).await;
        }
    });

    // 4. Embedded native backup worker loop.
    let backup_mode = std::env::var("DEEPSEEK_BACKUP_WORKER")
        .unwrap_or_else(|_| "embedded".into())
        .trim()
        .to_ascii_lowercase();
    if backup_mode != "disabled" {
        let backup_interval = env_u64_clamped(
            "DEEPSEEK_BACKUP_TICK_SECONDS",
            DEFAULT_BACKUP_TICK_SECS,
            5,
            3600,
        );
        let stop_backup = Arc::clone(&stop);
        let root_backup = root.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(backup_interval));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if stop_backup.load(Ordering::Acquire) {
                    break;
                }
                let r = root_backup.clone();
                let _ =
                    tokio::task::spawn_blocking(move || backup_worker_tick(&r, None, None)).await;
            }
        });
    }

    Some(BackgroundWorkersHandle { stop, root })
}

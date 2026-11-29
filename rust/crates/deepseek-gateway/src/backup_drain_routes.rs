//! Target drain routes (S4):
//! - `GET /api/workspace/backup-targets/{target_id}/drain`
//! - `POST /api/workspace/backup-targets/{target_id}/drain`
//! - `POST /api/workspace/backup-targets/{target_id}/drain/cancel`
//!
//! `.backup-drains/drains.sqlite3` belongs to `backup_drain_store` (a declared
//! native data domain). Reads open existing SQLite read-only and return `404`
//! without creating `.backup-drains/` when missing. Mutations fail closed with
//! `409 NATIVE_BACKUP_DRAIN_WRITE_NOT_OWNED` unless `DEEPSEEK_RUNTIME_MODE=python_disabled`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::Path as AxumPath;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use deepseek_policy::app_error::AppError;
use deepseek_policy::backup_writer_lease::active_writer_lease;
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::backup_catalog_routes::{
    list_registered_targets, open_readonly_sqlite, registered_target, unix_seconds,
    utc_iso_from_unix,
};
use crate::resilience_action_exec::read_json_dir_records;
use crate::resilience_advisory_routes::list_policies_readonly;
use crate::route_support;

const BODY_LIMIT: i64 = 16_000;
const WRITE_NOT_OWNED: &str = "NATIVE_BACKUP_DRAIN_WRITE_NOT_OWNED";

pub fn router() -> Router {
    Router::new()
        .route(
            "/api/workspace/backup-targets/:target_id/drain",
            any(dispatch_drain),
        )
        .route(
            "/api/workspace/backup-targets/:target_id/drain/cancel",
            any(dispatch_drain_cancel),
        )
}

fn drain_db_path() -> PathBuf {
    crate::data_routes::workspace_root()
        .join(".backup-drains")
        .join("drains.sqlite3")
}

fn valid_target_id(target_id: &str) -> bool {
    !target_id.is_empty()
        && target_id != "."
        && target_id != ".."
        && !target_id.contains('/')
        && !target_id.contains('\\')
        && !target_id.contains('\0')
}

async fn dispatch_drain(
    method: Method,
    AxumPath(target_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method == Method::GET || method == Method::HEAD {
        let is_head = method == Method::HEAD;
        return match tokio::task::spawn_blocking(move || read_drain_job(&target_id)).await {
            Ok(Ok(Some(_))) if is_head => StatusCode::OK.into_response(),
            Ok(Ok(Some(job))) => axum::Json(job).into_response(),
            Ok(Ok(None)) => {
                let err = AppError::not_found("No drain job for target");
                if is_head {
                    StatusCode::NOT_FOUND.into_response()
                } else {
                    route_support::app_error_response(err)
                }
            }
            Ok(Err(error)) if is_head => StatusCode::from_u16(error.status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                .into_response(),
            Ok(Err(error)) => route_support::app_error_response(error),
            Err(_) => {
                if is_head {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                } else {
                    route_support::app_error_response(route_support::unhandled_error())
                }
            }
        };
    }
    if method == Method::POST {
        return match tokio::task::spawn_blocking(move || {
            handle_start_drain(&target_id, &headers, &body)
        })
        .await
        {
            Ok(Ok(job)) => axum::Json(job).into_response(),
            Ok(Err(error)) => route_support::app_error_response(error),
            Err(_) => route_support::app_error_response(route_support::unhandled_error()),
        };
    }
    route_support::method_not_allowed()
}

async fn dispatch_drain_cancel(
    method: Method,
    AxumPath(target_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return route_support::options_response();
    }
    if method != Method::POST {
        return route_support::method_not_allowed();
    }
    match tokio::task::spawn_blocking(move || handle_cancel_drain(&target_id, &headers, &body))
        .await
    {
        Ok(Ok(job)) => axum::Json(job).into_response(),
        Ok(Err(error)) => route_support::app_error_response(error),
        Err(_) => route_support::app_error_response(route_support::unhandled_error()),
    }
}

fn drain_row_to_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let drain_id: String = row.get(0)?;
    let target_id: String = row.get(1)?;
    let phase: String = row.get(2)?;
    let reason: Option<String> = row.get(3)?;
    let started_at: String = row.get(4)?;
    let updated_at: String = row.get(5)?;
    let protected_points: i64 = row.get::<_, Option<i64>>(6)?.unwrap_or(0);
    let remaining_copies: i64 = row.get::<_, Option<i64>>(7)?.unwrap_or(0);
    let active_rebalances: i64 = row.get::<_, Option<i64>>(8)?.unwrap_or(0);
    let bytes_remaining: i64 = row.get::<_, Option<i64>>(9)?.unwrap_or(0);
    let error: Option<String> = row.get(10)?;
    Ok(json!({
        "drainId": drain_id,
        "targetId": target_id,
        "phase": phase,
        "drainState": phase,
        "reason": reason,
        "startedAt": started_at,
        "updatedAt": updated_at,
        "protectedRecoveryPoints": protected_points,
        "remainingRequiredCopies": remaining_copies,
        "activeRebalances": active_rebalances,
        "bytesRemaining": bytes_remaining,
        "error": error,
    }))
}

fn query_drain_job(conn: &Connection, target_id: &str) -> Result<Option<Value>, AppError> {
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'target_drain_jobs'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|_| route_support::unhandled_error())?
        .unwrap_or(false);
    if !has_table {
        return Ok(None);
    }
    conn.query_row(
        "SELECT drain_id, target_id, phase, reason, started_at, updated_at, \
         protected_recovery_points, remaining_required_copies, active_rebalances, \
         bytes_remaining, error \
         FROM target_drain_jobs WHERE target_id = ?1",
        [target_id],
        drain_row_to_json,
    )
    .optional()
    .map_err(|_| route_support::unhandled_error())
}

fn read_drain_job(target_id: &str) -> Result<Option<Value>, AppError> {
    if !valid_target_id(target_id) {
        return Err(AppError::invalid_payload("Invalid target id"));
    }
    let db = drain_db_path();
    let Some(conn) = open_readonly_sqlite(&db)? else {
        return Ok(None);
    };
    query_drain_job(&conn, target_id)
}

fn open_drain_db_rw(path: &Path) -> Result<Connection, AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| route_support::unhandled_error())?;
    }
    let conn = Connection::open(path).map_err(|_| route_support::unhandled_error())?;
    conn.busy_timeout(Duration::from_millis(5000))
        .map_err(|_| route_support::unhandled_error())?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA busy_timeout=5000;
         CREATE TABLE IF NOT EXISTS target_drain_jobs (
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
         CREATE INDEX IF NOT EXISTS idx_drain_phase ON target_drain_jobs(phase);",
    )
    .map_err(|_| route_support::unhandled_error())?;
    Ok(conn)
}

fn non_empty_reason(payload: &serde_json::Map<String, Value>, default_reason: &str) -> String {
    match payload.get("reason") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(other) if !other.is_null() && other != &Value::Bool(false) => {
            let rendered = deepseek_policy::python_json::value_str(other);
            if rendered.is_empty() {
                default_reason.to_string()
            } else {
                rendered
            }
        }
        _ => default_reason.to_string(),
    }
}

fn handle_start_drain(
    target_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, AppError> {
    if !valid_target_id(target_id) {
        return Err(AppError::invalid_payload("Invalid target id"));
    }
    let payload = route_support::read_json_object(headers, body, BODY_LIMIT)?;
    route_support::require_native_store("backup_drain_store", WRITE_NOT_OWNED)?;
    let _target = registered_target(target_id).map_err(|err| {
        if err.status == 404 {
            AppError::not_found(format!("Target {target_id} not found in registry"))
        } else {
            err
        }
    })?;
    let reason = non_empty_reason(&payload, "administrative-drain");
    let drain_id = format!("drain_{}", SystemEntropy.new_id()?);
    let now = utc_iso_from_unix(unix_seconds());
    let conn = open_drain_db_rw(&drain_db_path())?;
    conn.execute(
        "INSERT INTO target_drain_jobs(\
            drain_id, target_id, phase, reason, started_at, updated_at, \
            protected_recovery_points, remaining_required_copies, active_rebalances, bytes_remaining, error\
        ) VALUES (?1, ?2, 'draining', ?3, ?4, ?4, 0, 0, 0, 0, NULL) \
        ON CONFLICT(target_id) DO UPDATE SET \
            drain_id = excluded.drain_id, \
            phase = 'draining', \
            reason = excluded.reason, \
            updated_at = excluded.updated_at, \
            error = NULL",
        (&drain_id, target_id, &reason, &now),
    )
    .map_err(|_| route_support::unhandled_error())?;
    query_drain_job(&conn, target_id)
        .map(|opt| opt.unwrap_or_else(|| Value::Object(Default::default())))
}

fn handle_cancel_drain(
    target_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, AppError> {
    if !valid_target_id(target_id) {
        return Err(AppError::invalid_payload("Invalid target id"));
    }
    let payload = route_support::read_json_object(headers, body, BODY_LIMIT)?;
    route_support::require_native_store("backup_drain_store", WRITE_NOT_OWNED)?;
    let _target = registered_target(target_id).map_err(|err| {
        if err.status == 404 {
            AppError::not_found(format!("Target {target_id} not found in registry"))
        } else {
            err
        }
    })?;
    let reason = non_empty_reason(&payload, "operator-cancelled");
    let now = utc_iso_from_unix(unix_seconds());
    let conn = open_drain_db_rw(&drain_db_path())?;
    conn.execute(
        "UPDATE target_drain_jobs SET phase = 'cancelled', error = ?1, updated_at = ?2 WHERE target_id = ?3",
        (&reason, &now, target_id),
    )
    .map_err(|_| route_support::unhandled_error())?;
    query_drain_job(&conn, target_id)
        .map(|opt| opt.unwrap_or_else(|| Value::Object(Default::default())))
}

struct LiveDrainCopy {
    policy_id: String,
    backup_id: String,
    logical_id: String,
    object_set_digest: String,
    committed_at: String,
    physical_bytes: i64,
    metadata: Map<String, Value>,
}

fn load_live_drain_copies(root: &Path, target_id: &str) -> Vec<LiveDrainCopy> {
    let dr_db = root.join(".backup-dr").join("evidence.sqlite3");
    let Ok(Some(conn)) = open_readonly_sqlite(&dr_db) else {
        return Vec::new();
    };
    if !crate::resilience_read_routes::table_exists(&conn, "recovery_point_copies").unwrap_or(false)
    {
        return Vec::new();
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT policy_id, backup_id, logical_id, COALESCE(object_set_digest, ''),
                committed_at, COALESCE(metadata_json, '{}')
         FROM recovery_point_copies
         WHERE target_id = ?1 AND recoverable != 0 AND state = 'healthy'
         ORDER BY committed_at ASC, logical_id ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([target_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (policy_id, backup_id, logical_id, object_set_digest, committed_at, meta_raw) in
        rows.flatten()
    {
        let metadata: Map<String, Value> = serde_json::from_str(&meta_raw).unwrap_or_default();
        let physical_bytes = metadata
            .get("physicalBytes")
            .or_else(|| metadata.get("ciphertextBytes"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        out.push(LiveDrainCopy {
            policy_id,
            backup_id,
            logical_id,
            object_set_digest,
            committed_at,
            physical_bytes,
            metadata,
        });
    }
    out
}

fn active_backup_run_targets(root: &Path, target_id: &str) -> bool {
    let sched_db = root.join(".scheduler").join("backup_scheduler.sqlite3");
    let Ok(Some(conn)) = open_readonly_sqlite(&sched_db) else {
        return false;
    };
    if !crate::resilience_read_routes::table_exists(&conn, "backup_runs").unwrap_or(false) {
        return false;
    }
    let policies = list_policies_readonly(root).unwrap_or_default();
    let mut target_for_policy = std::collections::HashMap::new();
    for policy in policies {
        if let Some(pid) = policy.get("policyId").and_then(Value::as_str) {
            let tid = policy
                .get("primaryTargetId")
                .or_else(|| policy.get("targetId"))
                .and_then(Value::as_str)
                .unwrap_or("managed-local")
                .to_string();
            target_for_policy.insert(pid.to_string(), tid);
        }
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT policy_id FROM backup_runs
         WHERE phase IN ('leased', 'snapshotting', 'encrypting', 'staging', 'publishing', 'pruning')",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
        return false;
    };
    rows.flatten().any(|pid| {
        target_for_policy
            .get(&pid)
            .map(String::as_str)
            .unwrap_or("")
            == target_id
    })
}

fn find_drain_blockers(root: &Path, target_id: &str) -> Vec<&'static str> {
    let mut blockers = Vec::new();
    let Ok(target) = registered_target(target_id) else {
        blockers.push("target-unavailable");
        return blockers;
    };
    let kind = target
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("filesystem");
    if kind == "filesystem" {
        if let Some(path_str) = target.get("path").and_then(Value::as_str) {
            if !path_str.is_empty() && active_writer_lease(Path::new(path_str), None) {
                blockers.push("active-writer-lease");
            }
        }
    }
    if active_backup_run_targets(root, target_id) {
        blockers.push("active-backup-run");
    }
    if let Ok(store) = crate::backup_target_store::open_target_store(target_id, false) {
        if !crate::backup_target_store::restore_hold_digests_store(
            &store,
            deepseek_policy::backup_retention::chrono::Utc::now(),
        )
        .is_empty()
        {
            blockers.push("active-source-hold");
        }
    }
    let repairs = read_json_dir_records(&root.join(".backup-replication").join("repairs"));
    if repairs.iter().any(|r| {
        r.get("sourceTargetId").and_then(Value::as_str) == Some(target_id)
            && !matches!(
                r.get("phase").and_then(Value::as_str).unwrap_or(""),
                "complete" | "repaired" | "failed" | "cancelled"
            )
    }) {
        blockers.push("active-repair-source");
    }
    let rebalances = read_json_dir_records(&root.join(".backup-rebalance"));
    if rebalances.iter().any(|r| {
        r.get("sourceTargetId").and_then(Value::as_str) == Some(target_id)
            && !matches!(
                r.get("phase").and_then(Value::as_str).unwrap_or(""),
                "complete" | "failed" | "cancelled"
            )
    }) {
        blockers.push("active-rebalance-source");
    }
    let ret_db = root.join(".backup-retirements").join("retirements.sqlite3");
    if let Ok(Some(conn)) = open_readonly_sqlite(&ret_db) {
        if crate::resilience_read_routes::table_exists(&conn, "copy_retirement_jobs")
            .unwrap_or(false)
        {
            let pending: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM copy_retirement_jobs
                     WHERE target_id = ?1
                       AND phase NOT IN ('reclaimed', 'rejected', 'failed', 'gc-reconciliation-required')",
                    [target_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if pending > 0 {
                blockers.push("pending-retirement");
            }
        }
    }
    blockers
}

fn has_retirement_job_for_copy(
    root: &Path,
    target_id: &str,
    policy_id: &str,
    backup_id: &str,
) -> bool {
    let ret_db = root.join(".backup-retirements").join("retirements.sqlite3");
    let Ok(Some(conn)) = open_readonly_sqlite(&ret_db) else {
        return false;
    };
    if !crate::resilience_read_routes::table_exists(&conn, "copy_retirement_jobs").unwrap_or(false)
    {
        return false;
    }
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM copy_retirement_jobs
             WHERE target_id = ?1 AND policy_id = ?2 AND backup_id = ?3
               AND phase NOT IN ('rejected', 'failed', 'cancelled')",
            params![target_id, policy_id, backup_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    count > 0
}

fn mark_target_drained_local(root: &Path, target_id: &str, now: &str) {
    let control_db = root.join(".backup-control").join("control.sqlite3");
    if control_db.is_file() {
        if let Ok(conn) = Connection::open(&control_db) {
            let _ = conn.busy_timeout(Duration::from_secs(5));
            let row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT generation, payload_json FROM control_targets WHERE target_id = ?1",
                    [target_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((generation, payload_json)) = row {
                if let Ok(mut doc) = serde_json::from_str::<Value>(&payload_json) {
                    if let Some(obj) = doc.as_object_mut() {
                        obj.insert("drainState".into(), json!("drained"));
                        obj.insert("drainedAt".into(), json!(now));
                    }
                    if let Ok(encoded) = serde_json::to_string(&doc) {
                        let _ = conn.execute(
                            "UPDATE control_targets SET generation = ?1, payload_json = ?2, updated_at = ?3 WHERE target_id = ?4",
                            params![generation + 1, encoded, now, target_id],
                        );
                    }
                }
            }
        }
    }
    let target_file = root
        .join(".backup-targets")
        .join(format!("{target_id}.json"));
    if target_file.is_file() {
        if let Ok(raw) = fs::read_to_string(&target_file) {
            if let Ok(mut doc) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = doc.as_object_mut() {
                    obj.insert("drainState".into(), json!("drained"));
                    obj.insert("drainedAt".into(), json!(now));
                }
                let _ = route_support::write_json_atomic(&target_file, &doc);
            }
        }
    }
}

struct DrainProgressUpdate<'a> {
    target_id: &'a str,
    phase: &'a str,
    protected_points: i64,
    remaining_copies: i64,
    active_rebalances: i64,
    bytes_remaining: i64,
    error: Option<&'a str>,
    now: &'a str,
}

fn update_drain_progress(conn: &Connection, update: &DrainProgressUpdate<'_>) {
    let _ = conn.execute(
        "UPDATE target_drain_jobs
         SET phase = ?1, protected_recovery_points = ?2, remaining_required_copies = ?3,
             active_rebalances = ?4, bytes_remaining = ?5, error = ?6, updated_at = ?7
         WHERE target_id = ?8",
        params![
            update.phase,
            update.protected_points,
            update.remaining_copies,
            update.active_rebalances,
            update.bytes_remaining,
            update.error,
            update.now,
            update.target_id,
        ],
    );
}

fn pick_evacuation_dest(
    targets: &[Value],
    src_target_id: &str,
    existing_copy_targets: &std::collections::HashSet<String>,
) -> Option<String> {
    let candidates: Vec<&Value> = targets
        .iter()
        .filter(|t| {
            let tid = t.get("targetId").and_then(Value::as_str).unwrap_or("");
            let drain_state = t
                .get("drainState")
                .and_then(Value::as_str)
                .unwrap_or("active");
            !tid.is_empty()
                && tid != src_target_id
                && !matches!(drain_state, "draining" | "drained")
        })
        .collect();
    if let Some(fresh) = candidates.iter().find(|t| {
        let tid = t.get("targetId").and_then(Value::as_str).unwrap_or("");
        !existing_copy_targets.contains(tid)
    }) {
        return fresh
            .get("targetId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
    candidates
        .first()
        .and_then(|t| t.get("targetId").and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

/// Drive non-terminal target drain jobs natively under `python_disabled`.
pub(crate) fn process_pending_drains(root: &Path, limit: usize) -> usize {
    if !crate::python_is_de_authorised()
        || route_support::require_native_store("backup_drain_store", WRITE_NOT_OWNED).is_err()
    {
        return 0;
    }
    let db_path = root.join(".backup-drains").join("drains.sqlite3");
    if !db_path.is_file() {
        return 0;
    }
    let Ok(conn) = open_drain_db_rw(&db_path) else {
        return 0;
    };
    let mut target_ids: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT target_id FROM target_drain_jobs
         WHERE phase NOT IN ('drained', 'cancelled', 'failed')
         ORDER BY updated_at ASC LIMIT ?1",
    ) {
        if let Ok(rows) = stmt.query_map([i64::try_from(limit.clamp(1, 50)).unwrap_or(5)], |r| {
            r.get::<_, String>(0)
        }) {
            target_ids = rows.flatten().collect();
        }
    }
    if target_ids.is_empty() {
        return 0;
    }
    let targets = list_registered_targets().unwrap_or_default();
    let dr_db = root.join(".backup-dr").join("evidence.sqlite3");
    let mut processed = 0usize;

    for target_id in target_ids {
        let now = utc_iso_from_unix(unix_seconds());
        let live_copies = load_live_drain_copies(root, &target_id);
        if live_copies.is_empty() {
            let blockers = find_drain_blockers(root, &target_id);
            if blockers.is_empty() {
                mark_target_drained_local(root, &target_id, &now);
                update_drain_progress(
                    &conn,
                    &DrainProgressUpdate {
                        target_id: &target_id,
                        phase: "drained",
                        protected_points: 0,
                        remaining_copies: 0,
                        active_rebalances: 0,
                        bytes_remaining: 0,
                        error: None,
                        now: &now,
                    },
                );
            } else {
                let err_msg = blockers.join(",");
                update_drain_progress(
                    &conn,
                    &DrainProgressUpdate {
                        target_id: &target_id,
                        phase: "waiting-for-gc",
                        protected_points: 0,
                        remaining_copies: 0,
                        active_rebalances: 0,
                        bytes_remaining: 0,
                        error: Some(&err_msg),
                        now: &now,
                    },
                );
            }
            processed += 1;
            continue;
        }

        let live_total = i64::try_from(live_copies.len()).unwrap_or(0);
        let remaining_bytes: i64 = live_copies
            .iter()
            .fold(0i64, |acc, c| acc.saturating_add(c.physical_bytes));
        let mut triggered = 0i64;
        for copy in live_copies.iter().take(5) {
            let mut copy_targets = std::collections::HashSet::new();
            if let Ok(Some(dr_conn)) = open_readonly_sqlite(&dr_db) {
                if let Ok(existing) = crate::backup_dr_status_routes::list_logical_recovery_copies(
                    Some(&dr_conn),
                    Some(&copy.policy_id),
                    Some(&copy.backup_id),
                    None,
                    100,
                ) {
                    for item in existing {
                        if item.get("recoverable").and_then(Value::as_bool) == Some(true)
                            && item.get("state").and_then(Value::as_str) == Some("healthy")
                        {
                            if let Some(tid) = item.get("targetId").and_then(Value::as_str) {
                                copy_targets.insert(tid.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(dest_tid) = pick_evacuation_dest(&targets, &target_id, &copy_targets) {
                let dest_has_copy = copy_targets.contains(&dest_tid)
                    || crate::backup_rebalance_routes::evacuate_copy_for_drain(
                        root,
                        &copy.policy_id,
                        &copy.backup_id,
                        &target_id,
                        &dest_tid,
                        &copy.logical_id,
                        &copy.object_set_digest,
                        &copy.committed_at,
                        copy.metadata.clone(),
                    )
                    .is_ok();
                if !copy_targets.contains(&dest_tid) && dest_has_copy {
                    triggered += 1;
                }
                if dest_has_copy
                    && !has_retirement_job_for_copy(
                        root,
                        &target_id,
                        &copy.policy_id,
                        &copy.backup_id,
                    )
                {
                    let _ = crate::backup_retirement_routes::insert_job(
                        copy.policy_id.clone(),
                        copy.backup_id.clone(),
                        target_id.clone(),
                        "autonomous-drain-evacuation".to_string(),
                    );
                }
            }
        }
        update_drain_progress(
            &conn,
            &DrainProgressUpdate {
                target_id: &target_id,
                phase: "evacuating",
                protected_points: live_total,
                remaining_copies: live_total,
                active_rebalances: triggered,
                bytes_remaining: remaining_bytes,
                error: None,
                now: &now,
            },
        );
        processed += 1;
    }
    processed
}

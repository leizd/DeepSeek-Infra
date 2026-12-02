//! `POST/GET /api/workspace/backup-retirements` and `GET .../{job_id}`, plus
//! native `execute_copy_retirement_job` / `process_pending_retirements` GC execution.
//!
//! Creates and advances `copy_retirement_jobs` in `.backup-retirements/retirements.sqlite3`
//! under `DEEPSEEK_RUNTIME_MODE=python_disabled` (default mode refuses writes with
//! `409 NATIVE_BACKUP_RETIREMENT_WRITE_NOT_OWNED` without creating directories).
//! Reads of a missing database return an empty list or 404 and do not mkdir.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path as AxumPath, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::backup_retention::chrono::Utc;
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::python_json::{dumps_compact, value_str};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::backup_catalog_routes::{list_registered_targets, open_readonly_sqlite};
use crate::backup_dr_audit_routes::{
    commit_marker_valid, compute_hash_without_field, open_dr_ledger_write, retirement_marker_valid,
    sha256_hex,
};
use crate::backup_dr_status_routes::{list_logical_recovery_copies, table_columns};
use crate::backup_retention_routes::{is_source_held, load_backup_policy};
use crate::backup_target_store::{
    TargetStore, TargetWriterGuard, object_rel_key, open_target_store, restore_hold_digests_store,
};
use crate::resilience_action_exec::read_json_dir_records;

const BODY_LIMIT: usize = 16_000;
const LIST_LIMIT: i64 = 200;
const WRITE_NOT_OWNED: &str = "NATIVE_BACKUP_RETIREMENT_WRITE_NOT_OWNED";

pub fn router() -> Router {
    Router::new()
        .route(
            "/api/workspace/backup-retirements",
            get(list_jobs).post(create_job),
        )
        .route("/api/workspace/backup-retirements/:job_id", get(get_job))
}

#[derive(Debug, Deserialize, Default)]
struct ListQuery {
    #[serde(rename = "policyId")]
    policy_id: Option<String>,
    #[serde(rename = "targetId")]
    target_id: Option<String>,
    phase: Option<String>,
}

struct StoredJob {
    job_id: String,
    policy_id: String,
    backup_id: String,
    target_id: String,
    phase: String,
    created_at: String,
    updated_at: String,
    error: Option<String>,
    reason: Option<String>,
    bytes_reclaimed: Option<i64>,
    sim_metadata: Option<String>,
}

async fn create_job(headers: HeaderMap, body: Result<Bytes, BytesRejection>) -> Response {
    let payload = match read_object(&headers, body) {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let policy_id = required_id(&payload, "policyId");
    let backup_id = required_id(&payload, "backupId");
    let target_id = required_id(&payload, "targetId");
    if policy_id.is_empty() || backup_id.is_empty() || target_id.is_empty() {
        return error_response(AppError::invalid_payload(
            "policyId, backupId, and targetId are required",
        ));
    }
    let reason = reason_text(&payload);
    blocking(move || insert_job(policy_id, backup_id, target_id, reason)).await
}

async fn get_job(AxumPath(job_id): AxumPath<String>) -> Response {
    blocking(move || match load_one(&job_id)? {
        Some(job) => Ok(job),
        None => Err(AppError::not_found("Retirement job not found")),
    })
    .await
}

async fn list_jobs(Query(query): Query<ListQuery>) -> Response {
    blocking(move || {
        let jobs = load_list(
            present_filter(query.policy_id),
            present_filter(query.target_id),
            present_filter(query.phase),
        )?;
        Ok(json!({"jobs": jobs}))
    })
    .await
}

async fn blocking(work: impl FnOnce() -> Result<Value, AppError> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error_response(error),
        Err(_) => error_response(server_error()),
    }
}

pub(crate) fn insert_job(
    policy_id: String,
    backup_id: String,
    target_id: String,
    reason: String,
) -> Result<Value, AppError> {
    // Checked before any filesystem touch. A 409 must not create the directory
    // the Python worker still owns.
    if !crate::may_write_native_store("backup_retirement_store") {
        return Err(write_not_owned());
    }
    let path = db_path();
    let mut conn = connect_write(&path)?;
    let job_id = format!("retire_{}", SystemEntropy.new_id()?);
    let now = utc_iso_from_unix(unix_seconds());
    let tx = conn.transaction().map_err(|_| server_error())?;
    tx.execute(
        "INSERT INTO copy_retirement_jobs(
            job_id, policy_id, backup_id, target_id, phase, created_at,
            updated_at, error, reason, bytes_reclaimed, sim_metadata
        ) VALUES (?1, ?2, ?3, ?4, 'requested', ?5, ?6, NULL, ?7, 0, '{}')",
        (
            &job_id, &policy_id, &backup_id, &target_id, &now, &now, &reason,
        ),
    )
    .map_err(|_| server_error())?;
    let job = read_job(&tx, &job_id, true)?.ok_or_else(server_error)?;
    tx.commit().map_err(|_| server_error())?;
    Ok(job)
}

fn load_one(job_id: &str) -> Result<Option<Value>, AppError> {
    let path = db_path();
    let Some(conn) = open_for_read(&path)? else {
        return Ok(None);
    };
    let has_reason = column_exists(&conn, "reason")?;
    read_job(&conn, job_id, has_reason)
}

fn load_list(
    policy_id: Option<String>,
    target_id: Option<String>,
    phase: Option<String>,
) -> Result<Vec<Value>, AppError> {
    let path = db_path();
    let Some(conn) = open_for_read(&path)? else {
        return Ok(Vec::new());
    };
    if !table_exists(&conn)? {
        return Err(server_error());
    }
    let has_reason = column_exists(&conn, "reason")?;
    let reason_sql = if has_reason {
        "reason"
    } else {
        "NULL AS reason"
    };
    // Same predicate shape as `list_copy_retirement_jobs`: a missing or empty
    // filter is absent from the SQL, not compared against an empty string.
    let mut sql = format!(
        "SELECT job_id, policy_id, backup_id, target_id, phase, created_at, updated_at, \
         error, {reason_sql}, bytes_reclaimed, sim_metadata \
         FROM copy_retirement_jobs WHERE 1=1"
    );
    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::new();
    if let Some(value) = policy_id.as_ref() {
        sql.push_str(" AND policy_id = ?");
        values.push(value);
    }
    if let Some(value) = target_id.as_ref() {
        sql.push_str(" AND target_id = ?");
        values.push(value);
    }
    if let Some(value) = phase.as_ref() {
        sql.push_str(" AND phase = ?");
        values.push(value);
    }
    sql.push_str(" ORDER BY created_at DESC LIMIT ?");
    let limit = LIST_LIMIT;
    values.push(&limit);
    let mut statement = conn.prepare(&sql).map_err(|_| server_error())?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values), read_stored)
        .map_err(|_| server_error())?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(to_json(row.map_err(|_| server_error())?)?);
    }
    Ok(jobs)
}

/// Missing file: no connection and no directory. Existing file while Python is
/// still authoritative: read-only, so journal mode and the `reason` migration
/// stay Python's. Once Python is de-authorised this process is the writer, and
/// opening the existing file applies the same schema migration `_connect` does.
fn open_for_read(path: &Path) -> Result<Option<Connection>, AppError> {
    if !path.is_file() {
        return Ok(None);
    }
    if crate::may_write_native_store("backup_retirement_store") {
        return Ok(Some(connect_write(path)?));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| server_error())?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|_| server_error())?;
    Ok(Some(conn))
}

fn connect_write(path: &Path) -> Result<Connection, AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| server_error())?;
    }
    let conn = Connection::open(path).map_err(|_| server_error())?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|_| server_error())?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|_| server_error())?;
    ensure_schema(&conn)?;
    Ok(conn)
}

fn ensure_schema(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS copy_retirement_jobs (
            job_id TEXT PRIMARY KEY,
            policy_id TEXT NOT NULL,
            backup_id TEXT NOT NULL,
            target_id TEXT NOT NULL,
            phase TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            error TEXT,
            reason TEXT,
            bytes_reclaimed INTEGER DEFAULT 0,
            sim_metadata TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_retirement_phase ON copy_retirement_jobs(phase);
        CREATE INDEX IF NOT EXISTS idx_retirement_target ON copy_retirement_jobs(target_id, policy_id);",
    )
    .map_err(|_| server_error())?;
    if !column_exists(conn, "reason")? {
        conn.execute(
            "ALTER TABLE copy_retirement_jobs ADD COLUMN reason TEXT",
            [],
        )
        .map_err(|_| server_error())?;
    }
    Ok(())
}

fn read_job(conn: &Connection, job_id: &str, has_reason: bool) -> Result<Option<Value>, AppError> {
    if !table_exists(conn)? {
        return Err(server_error());
    }
    let reason_sql = if has_reason {
        "reason"
    } else {
        "NULL AS reason"
    };
    let sql = format!(
        "SELECT job_id, policy_id, backup_id, target_id, phase, created_at, updated_at, \
         error, {reason_sql}, bytes_reclaimed, sim_metadata \
         FROM copy_retirement_jobs WHERE job_id = ?1"
    );
    let stored = conn
        .query_row(&sql, [job_id], read_stored)
        .optional()
        .map_err(|_| server_error())?;
    stored.map(to_json).transpose()
}

fn read_stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredJob> {
    Ok(StoredJob {
        job_id: row.get(0)?,
        policy_id: row.get(1)?,
        backup_id: row.get(2)?,
        target_id: row.get(3)?,
        phase: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        error: row.get(7)?,
        reason: row.get(8)?,
        bytes_reclaimed: row.get(9)?,
        sim_metadata: row.get(10)?,
    })
}

fn to_json(job: StoredJob) -> Result<Value, AppError> {
    Ok(json!({
        "jobId": job.job_id,
        "policyId": job.policy_id,
        "backupId": job.backup_id,
        "targetId": job.target_id,
        "phase": job.phase,
        "createdAt": job.created_at,
        "updatedAt": job.updated_at,
        "error": job.error,
        "reason": job.reason,
        "bytesReclaimed": job.bytes_reclaimed,
        "simMetadata": sim_metadata_value(job.sim_metadata)?,
    }))
}

/// `json.loads(sim_metadata or "{}")`. Invalid text is the oracle's unhandled
/// `JSONDecodeError`, which the edge turns into `500 Server error`.
fn sim_metadata_value(raw: Option<String>) -> Result<Value, AppError> {
    let text = raw
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "{}".to_string());
    serde_json::from_str(&text).map_err(|_| server_error())
}

fn table_exists(conn: &Connection) -> Result<bool, AppError> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'copy_retirement_jobs'",
        [],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|_| server_error())
}

fn column_exists(conn: &Connection, column: &str) -> Result<bool, AppError> {
    let mut statement = conn
        .prepare("PRAGMA table_info(copy_retirement_jobs)")
        .map_err(|_| server_error())?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|_| server_error())?;
    for name in names {
        if name.map_err(|_| server_error())? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn db_path() -> PathBuf {
    crate::data_routes::workspace_root()
        .join(".backup-retirements")
        .join("retirements.sqlite3")
}

/// `str(payload.get(key) or "").strip()`.
fn required_id(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .filter(|value| python_truthy(value))
        .map(value_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// `str(payload.get("reason") or "api-retirement-request")`. Not stripped.
fn reason_text(payload: &Value) -> String {
    payload
        .get("reason")
        .filter(|value| python_truthy(value))
        .map(value_str)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "api-retirement-request".to_string())
}

fn present_filter(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

fn read_object(
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Value, AppError> {
    let length = content_length(headers)?;
    if length == 0 {
        return Err(AppError::invalid_payload("Request body is empty"));
    }
    if length > BODY_LIMIT {
        return Err(AppError {
            status: 413,
            code: codes::UPLOAD_TOO_LARGE,
            message: "Request body is too large".into(),
        });
    }
    let bytes = body.map_err(|_| AppError {
        status: 413,
        code: codes::UPLOAD_TOO_LARGE,
        message: "Request body is too large".into(),
    })?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| AppError::invalid_payload(format!("Invalid JSON: {error}")))?;
    if !value.is_object() {
        return Err(AppError::invalid_payload(
            "Request body must be a JSON object",
        ));
    }
    Ok(value)
}

fn content_length(headers: &HeaderMap) -> Result<usize, AppError> {
    let raw = headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("0");
    let length = raw
        .parse::<i64>()
        .map_err(|_| AppError::invalid_payload("Invalid Content-Length"))?;
    if length < 0 {
        return Err(AppError::invalid_payload("Invalid Content-Length"));
    }
    Ok(length as usize)
}

fn write_not_owned() -> AppError {
    AppError {
        status: 409,
        code: WRITE_NOT_OWNED,
        message: "The backup retirement store is still written by the Python runtime, so this gateway refuses to mutate it.".into(),
    }
}

fn server_error() -> AppError {
    AppError {
        status: 500,
        code: codes::INTERNAL,
        message: "Server error".into(),
    }
}

fn error_response(error: AppError) -> Response {
    (
        StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"error": error.message, "code": error.code})),
    )
        .into_response()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// `datetime.now(timezone.utc).isoformat(timespec="seconds")` with `Z`.
fn utc_iso_from_unix(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let tod = unix_secs % 86_400;
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's `civil_from_days`. `z` is days since 1970-01-01.
fn civil_from_days(mut z: i64) -> (i64, u32, u32) {
    z += 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

const TERMINAL_PHASES: &[&str] = &["reclaimed", "rejected", "failed", "superseded", "cancelled"];

fn update_job_phase(
    path: &Path,
    job_id: &str,
    phase: &str,
    error: Option<&str>,
    bytes_reclaimed: Option<i64>,
    sim_metadata: Option<&Value>,
) -> Result<Value, AppError> {
    let conn = connect_write(path)?;
    let now = utc_iso_from_unix(unix_seconds());
    let sim_str = sim_metadata
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| server_error())?;
    conn.execute(
        "UPDATE copy_retirement_jobs
         SET phase = ?1,
             updated_at = ?2,
             error = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE error END,
             bytes_reclaimed = COALESCE(?4, bytes_reclaimed),
             sim_metadata = COALESCE(?5, sim_metadata)
         WHERE job_id = ?6",
        params![phase, now, error, bytes_reclaimed, sim_str, job_id],
    )
    .map_err(|_| server_error())?;
    read_job(&conn, job_id, true)?.ok_or_else(|| AppError::not_found("Retirement job not found"))
}

fn simulate_copy_removal_native(
    root: &Path,
    policy_id: &str,
    backup_id: &str,
    target_id: &str,
) -> (bool, bool, Value) {
    let policy = load_backup_policy(policy_id).ok();
    let dr_conn = open_readonly_sqlite(&root.join(".backup-dr").join("evidence.sqlite3"))
        .ok()
        .flatten();
    let copies = list_logical_recovery_copies(
        dr_conn.as_ref(),
        Some(policy_id),
        Some(backup_id),
        None,
        200,
    )
    .unwrap_or_default();
    let targets: BTreeMap<String, Value> = list_registered_targets()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| {
            t.get("targetId")
                .filter(|v| python_truthy(v))
                .map(value_str)
                .filter(|id| !id.is_empty())
                .map(|id| (id, t))
        })
        .collect();

    let mut remaining_targets = Vec::new();
    let mut remaining_domains = BTreeSet::new();
    for copy in &copies {
        let tid = copy.get("targetId").map(value_str).unwrap_or_default();
        if tid.is_empty() || tid == target_id {
            continue;
        }
        let state = copy
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("healthy");
        let recoverable = copy
            .get("recoverable")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !recoverable || matches!(state, "retired" | "missing" | "corrupt" | "deleted") {
            continue;
        }
        remaining_targets.push(tid.clone());
        let fd = targets
            .get(&tid)
            .and_then(|t| t.get("failureDomain"))
            .filter(|v| python_truthy(v))
            .map(value_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tid.clone());
        remaining_domains.insert(fd);
    }

    let repl = policy.as_ref().and_then(|p| p.get("replication"));
    let repl_enabled = repl
        .and_then(|r| r.get("enabled"))
        .is_some_and(python_truthy);
    let min_copies = if repl_enabled {
        repl.and_then(|r| r.get("minCopies"))
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1) as usize
    } else {
        policy
            .as_ref()
            .and_then(|p| p.get("minCopies"))
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1) as usize
    };
    let min_fds = if repl_enabled {
        repl.and_then(|r| r.get("minFailureDomains"))
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1) as usize
    } else {
        1
    };

    let held = is_source_held(target_id, backup_id, Utc::now());
    let topology_safe = !remaining_targets.is_empty()
        && remaining_targets.len() >= min_copies
        && remaining_domains.len() >= min_fds;
    let policy_safe = !held && topology_safe;
    let sim = json!({
        "policySafe": policy_safe,
        "protectedByHold": held,
        "remainingCopyCount": remaining_targets.len(),
        "remainingFailureDomainCount": remaining_domains.len(),
        "minCopiesRequired": min_copies,
        "minFailureDomainsRequired": min_fds,
    });
    (topology_safe, held, sim)
}

fn has_active_copy_dependency_native(
    root: &Path,
    retirements_db: &Path,
    target_id: &str,
    policy_id: &str,
    backup_id: &str,
    excluding_job_id: &str,
) -> bool {
    let rep_dir = root.join(".backup-replication");
    for job in read_json_dir_records(&rep_dir) {
        if job.get("policyId").map(value_str).as_deref() != Some(policy_id)
            || job.get("backupId").map(value_str).as_deref() != Some(backup_id)
        {
            continue;
        }
        let phase = job.get("phase").and_then(Value::as_str).unwrap_or("");
        if matches!(
            phase,
            "complete" | "completed" | "failed" | "aborted" | "cancelled"
        ) {
            continue;
        }
        let p_tid = job
            .get("primaryTargetId")
            .map(value_str)
            .unwrap_or_default();
        let r_tid = job
            .get("replicaTargetId")
            .map(value_str)
            .unwrap_or_default();
        if p_tid == target_id || r_tid == target_id {
            return true;
        }
    }
    for job in read_json_dir_records(&rep_dir.join("repairs")) {
        if job.get("backupId").map(value_str).as_deref() != Some(backup_id) {
            continue;
        }
        let phase = job.get("phase").and_then(Value::as_str).unwrap_or("");
        if matches!(
            phase,
            "complete" | "completed" | "failed" | "superseded" | "cancelled"
        ) {
            continue;
        }
        let s_tid = job.get("sourceTargetId").map(value_str).unwrap_or_default();
        let d_tid = job.get("destTargetId").map(value_str).unwrap_or_default();
        if s_tid == target_id || d_tid == target_id {
            return true;
        }
    }
    for job in read_json_dir_records(&root.join(".backup-rebalance")) {
        if job.get("backupId").map(value_str).as_deref() != Some(backup_id) {
            continue;
        }
        let phase = job.get("phase").and_then(Value::as_str).unwrap_or("");
        if matches!(phase, "complete" | "failed") {
            continue;
        }
        let s_tid = job.get("sourceTargetId").map(value_str).unwrap_or_default();
        let d_tid = job.get("destTargetId").map(value_str).unwrap_or_default();
        if s_tid == target_id || d_tid == target_id {
            return true;
        }
    }
    if let Ok(Some(conn)) = open_for_read(retirements_db) {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM copy_retirement_jobs
                 WHERE target_id = ?1 AND policy_id = ?2 AND backup_id = ?3
                   AND job_id != ?4
                   AND phase NOT IN ('reclaimed', 'rejected', 'failed', 'superseded', 'cancelled')",
                params![target_id, policy_id, backup_id, excluding_job_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if count > 0 {
            return true;
        }
    }
    let staging = root.join(".restore-staging");
    if let Ok(entries) = fs::read_dir(&staging) {
        for entry in entries.flatten() {
            let fetch_path = entry.path().join("remote-fetch.json");
            let Ok(raw) = fs::read_to_string(&fetch_path) else {
                continue;
            };
            let Ok(session) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let phase = session.get("phase").and_then(Value::as_str).unwrap_or("");
            if matches!(phase, "complete" | "aborted" | "rolled-back" | "failed") {
                continue;
            }
            let stid = session
                .get("activeSourceTargetId")
                .or_else(|| session.get("targetId"))
                .map(value_str)
                .unwrap_or_default();
            if stid == target_id
                && session.get("backupId").map(value_str).as_deref() == Some(backup_id)
            {
                return true;
            }
        }
    }
    false
}

struct FormalRetirementMetadata {
    receipt_bytes: Vec<u8>,
    receipt: Map<String, Value>,
    commit: Map<String, Value>,
}

fn read_formal_metadata_for_retirement(
    store: &TargetStore,
    policy_id: &str,
    backup_id: &str,
) -> Result<FormalRetirementMetadata, AppError> {
    let receipt_bytes = store
        .get_bytes(&format!("receipts/{backup_id}.json"), 0, None)?
        .ok_or_else(|| AppError::invalid_payload("retirement-formal-receipt-missing-or-invalid"))?;
    let receipt_val: Value = serde_json::from_slice(&receipt_bytes)
        .map_err(|_| AppError::invalid_payload("retirement-formal-receipt-missing-or-invalid"))?;
    let receipt = receipt_val
        .as_object()
        .cloned()
        .ok_or_else(|| AppError::invalid_payload("retirement-formal-receipt-missing-or-invalid"))?;

    let mut commit_val: Option<Value> = None;
    let direct_candidates = [
        format!("commits/{policy_id}/{backup_id}.json"),
        format!("commits/{policy_id}/{backup_id}.commit.json"),
    ];
    for key in &direct_candidates {
        if let Ok(Some(bytes)) = store.get_bytes(key, 0, None) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                commit_val = Some(val);
                break;
            }
        }
    }
    if commit_val.is_none() {
        if let Some(slot) = receipt
            .get("scheduleSlot")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let slot_key = crate::backup_target_store::commit_marker_rel_key(policy_id, slot);
            if let Ok(Some(val)) = store.read_json(&slot_key) {
                if val.get("backupId").and_then(Value::as_str) == Some(backup_id) {
                    commit_val = Some(val);
                }
            }
        }
    }
    if commit_val.is_none() {
        for meta in store.list_all_objects(&format!("commits/{policy_id}/"))? {
            if !meta.key.ends_with(".json") {
                continue;
            }
            if let Ok(Some(val)) = store.read_json(&meta.key) {
                if val.get("backupId").and_then(Value::as_str) == Some(backup_id) {
                    commit_val = Some(val);
                    break;
                }
            }
        }
    }
    let commit = commit_val
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| AppError::invalid_payload("retirement-formal-commit-missing-or-invalid"))?;
    if !commit_marker_valid(&commit) {
        return Err(AppError::invalid_payload(
            "retirement-formal-commit-missing-or-invalid",
        ));
    }
    let receipt_digest = sha256_hex(&receipt_bytes);
    if commit.get("receiptDigest").and_then(Value::as_str) != Some(receipt_digest.as_str()) {
        return Err(AppError::invalid_payload(
            "retirement-receipt-commit-binding-mismatch",
        ));
    }
    if receipt.get("backupId").and_then(Value::as_str) != Some(backup_id)
        || commit.get("backupId").and_then(Value::as_str) != Some(backup_id)
        || receipt.get("policyId").and_then(Value::as_str) != Some(policy_id)
        || commit.get("policyId").and_then(Value::as_str) != Some(policy_id)
    {
        return Err(AppError::invalid_payload("retirement-binding-mismatch"));
    }
    let r_target = receipt
        .get("targetId")
        .filter(|v| python_truthy(v))
        .map(value_str)
        .filter(|s| !s.is_empty());
    if let Some(rt) = r_target {
        if rt != store.target_id() {
            return Err(AppError::invalid_payload(
                "retirement-target-binding-mismatch",
            ));
        }
    }
    Ok(FormalRetirementMetadata {
        receipt_bytes,
        receipt,
        commit,
    })
}

fn collect_receipt_payload_keys(receipt: &Map<String, Value>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(filename) = receipt
        .get("filename")
        .filter(|v| python_truthy(v))
        .map(value_str)
    {
        if !filename.is_empty() {
            keys.insert(filename);
        }
    }
    if let Some(obj_dig) = receipt
        .get("objectDigest")
        .filter(|v| python_truthy(v))
        .map(value_str)
    {
        if !obj_dig.is_empty() {
            keys.insert(object_rel_key(&obj_dig));
        }
    }
    for array_key in ["objects", "components"] {
        if let Some(items) = receipt.get(array_key).and_then(Value::as_array) {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                if let Some(path) = obj
                    .get("path")
                    .or_else(|| obj.get("key"))
                    .filter(|v| python_truthy(v))
                    .map(value_str)
                {
                    if !path.is_empty() {
                        keys.insert(path);
                    }
                }
                if let Some(digest) = obj
                    .get("digest")
                    .or_else(|| obj.get("ciphertextDigest"))
                    .filter(|v| python_truthy(v))
                    .map(value_str)
                {
                    if !digest.is_empty() {
                        keys.insert(object_rel_key(&digest));
                        keys.insert(format!("ciphertext/sha256/{digest}"));
                    }
                }
            }
        }
    }
    keys
}

fn collect_retained_keys_across_target(
    store: &TargetStore,
    retiring_backup_id: &str,
) -> Result<HashSet<String>, String> {
    let mut retained = HashSet::new();
    let receipts = store
        .list_all_objects("receipts/")
        .map_err(|_| "receipt-list-failure".to_string())?;
    for meta in receipts {
        if !meta.key.ends_with(".json") {
            continue;
        }
        let receipt_bytes = store
            .get_bytes(&meta.key, 0, None)
            .map_err(|_| format!("receipt-read-failure:{}", meta.key))?
            .ok_or_else(|| format!("receipt-read-failure:{}", meta.key))?;
        let receipt_val: Value = serde_json::from_slice(&receipt_bytes)
            .map_err(|_| format!("receipt-parse-failure:{}", meta.key))?;
        let receipt = receipt_val
            .as_object()
            .ok_or_else(|| format!("receipt-parse-failure:{}", meta.key))?;
        let bid = receipt
            .get("backupId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                Path::new(&meta.key)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            });
        if bid == retiring_backup_id {
            continue;
        }
        let pid = receipt
            .get("policyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !pid.is_empty() && !bid.is_empty() {
            let marker_key = format!("retirements/{pid}/{bid}.json");
            if let Ok(Some(Value::Object(marker_obj))) = store.read_json(&marker_key) {
                if let Ok(other_meta) = read_formal_metadata_for_retirement(store, pid, &bid) {
                    if marker_obj.get("targetId").map(value_str).as_deref()
                        == Some(store.target_id())
                        && retirement_marker_valid(&marker_obj, &receipt_bytes, &other_meta.commit)
                    {
                        continue;
                    }
                }
            }
        }
        retained.extend(collect_receipt_payload_keys(receipt));
    }
    for digest in restore_hold_digests_store(store, Utc::now()) {
        retained.insert(object_rel_key(&digest));
        retained.insert(format!("ciphertext/sha256/{digest}"));
    }
    Ok(retained)
}

fn mark_copy_retired_in_ledger_and_index(
    root: &Path,
    target_id: &str,
    policy_id: &str,
    backup_id: &str,
    receipt: &Map<String, Value>,
    commit: &Map<String, Value>,
    marker: &Value,
) -> Result<(), AppError> {
    let now = utc_iso_from_unix(unix_seconds());
    let dr_db = root.join(".backup-dr").join("evidence.sqlite3");
    if dr_db.is_file() {
        let conn = open_dr_ledger_write()?;
        let cols = table_columns(&conn, "recovery_point_copies")?;
        if !cols.is_empty() {
            let osd = receipt
                .get("objectSetDigest")
                .or_else(|| commit.get("objectSetDigest"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let committed_at = commit
                .get("committedAt")
                .and_then(Value::as_str)
                .unwrap_or(&now);
            let logical_id = format!(
                "lrp_{policy_id}_{backup_id}_{}",
                if osd.len() >= 16 {
                    &osd[..16]
                } else if osd.is_empty() {
                    "na"
                } else {
                    osd
                }
            );
            let meta = json!({
                "retirementMarkerHash": marker.get("markerHash"),
                "retiredAt": marker.get("retiredAt"),
            });
            let meta_str = serde_json::to_string(&meta).unwrap_or_else(|_| "{}".to_string());
            let updated = conn
                .execute(
                    "UPDATE recovery_point_copies
                     SET recoverable = 0, state = 'retired', last_verified_at = ?1, metadata_json = ?2
                     WHERE target_id = ?3 AND policy_id = ?4 AND backup_id = ?5",
                    params![now, meta_str, target_id, policy_id, backup_id],
                )
                .unwrap_or(0);
            if updated == 0 {
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO logical_recovery_points (
                        logical_id, policy_id, backup_id, object_set_digest, committed_at,
                        snapshot_kind, retained, retired_at, metadata_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'full', 1, NULL, '{}')",
                    params![
                        logical_id,
                        policy_id,
                        backup_id,
                        (!osd.is_empty()).then_some(osd),
                        committed_at,
                    ],
                );
                let _ = conn.execute(
                    "INSERT INTO recovery_point_copies (
                        target_id, policy_id, backup_id, logical_id, object_set_digest, committed_at,
                        recoverable, role, mode, state, last_verified_at, metadata_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 'replica', 'required', 'retired', ?7, ?8)
                     ON CONFLICT(target_id, policy_id, backup_id) DO UPDATE SET
                        recoverable = 0,
                        state = 'retired',
                        last_verified_at = excluded.last_verified_at,
                        metadata_json = excluded.metadata_json",
                    params![
                        target_id,
                        policy_id,
                        backup_id,
                        logical_id,
                        (!osd.is_empty()).then_some(osd),
                        committed_at,
                        now,
                        meta_str,
                    ],
                );
            }
        }
    }
    let idx_db = root.join(".backup-index").join("index.sqlite3");
    if idx_db.is_file() {
        if let Ok(conn) = Connection::open(&idx_db) {
            let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
            let _ = conn.execute(
                "DELETE FROM committed_snapshots WHERE target_id = ?1 AND policy_id = ?2 AND backup_id = ?3",
                params![target_id, policy_id, backup_id],
            );
        }
    }
    Ok(())
}

/// Drive one CopyRetirementJob through topology/hold checks, immutable marker commit,
/// ledger retirement, and reference-counted payload GC under `python_disabled`.
pub(crate) fn execute_copy_retirement_job(job_id: &str) -> Result<Value, AppError> {
    if !crate::may_write_native_store("backup_retirement_store") {
        return Err(write_not_owned());
    }
    let root = crate::data_routes::workspace_root();
    let path = root.join(".backup-retirements").join("retirements.sqlite3");
    let job = load_one(job_id)?
        .ok_or_else(|| AppError::not_found(format!("Retirement job {job_id} not found")))?;
    let current_phase = job.get("phase").and_then(Value::as_str).unwrap_or("");
    if TERMINAL_PHASES.contains(&current_phase) {
        return Ok(job);
    }

    let policy_id = job.get("policyId").map(value_str).unwrap_or_default();
    let backup_id = job.get("backupId").map(value_str).unwrap_or_default();
    let target_id = job.get("targetId").map(value_str).unwrap_or_default();

    let _ = update_job_phase(&path, job_id, "checking-topology", None, None, None)?;
    let (topology_safe, held, sim) =
        simulate_copy_removal_native(&root, &policy_id, &backup_id, &target_id);
    if !topology_safe {
        return update_job_phase(
            &path,
            job_id,
            "rejected",
            Some(
                "topology-safety-constraint: removal would breach copy, failure-domain, region, or per-domain objectives",
            ),
            None,
            Some(&sim),
        );
    }

    let _ = update_job_phase(&path, job_id, "checking-holds", None, None, None)?;
    if held {
        return update_job_phase(
            &path,
            job_id,
            "rejected",
            Some("copy-protected-by-hold: active drill, recovery, or lease hold on target"),
            None,
            Some(&sim),
        );
    }
    if has_active_copy_dependency_native(&root, &path, &target_id, &policy_id, &backup_id, job_id) {
        return update_job_phase(
            &path,
            job_id,
            "waiting-for-dependencies",
            Some(
                "copy-protected-by-active-job: replication, repair, rebalance, recovery, or retirement still references the copy",
            ),
            None,
            Some(&sim),
        );
    }

    let mut marker_committed = false;
    let exec_result: Result<(i64, Value), AppError> = (|| {
        let store = open_target_store(&target_id, true)?;
        let FormalRetirementMetadata {
            receipt_bytes,
            receipt,
            commit,
        } = read_formal_metadata_for_retirement(&store, &policy_id, &backup_id)?;
        let _ = update_job_phase(
            &path,
            job_id,
            "committing-retirement-marker",
            None,
            None,
            None,
        )?;

        let retired_at = utc_iso_from_unix(unix_seconds());
        let expected_osd = receipt
            .get("objectSetDigest")
            .or_else(|| commit.get("objectSetDigest"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut marker_map = Map::new();
        marker_map.insert("schemaVersion".into(), json!(1));
        marker_map.insert("targetId".into(), json!(&target_id));
        marker_map.insert("policyId".into(), json!(&policy_id));
        marker_map.insert("backupId".into(), json!(&backup_id));
        marker_map.insert("receiptDigest".into(), json!(sha256_hex(&receipt_bytes)));
        marker_map.insert(
            "commitHash".into(),
            json!(
                commit
                    .get("commitHash")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ),
        );
        marker_map.insert("objectSetDigest".into(), json!(expected_osd));
        marker_map.insert("retirementJobId".into(), json!(job_id));
        marker_map.insert("retiredAt".into(), json!(retired_at));
        marker_map.insert(
            "reason".into(),
            json!(
                job.get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("copy-retirement")
            ),
        );
        let marker_hash = compute_hash_without_field(&marker_map, "markerHash");
        marker_map.insert("markerHash".into(), json!(marker_hash));
        let marker = Value::Object(marker_map);
        let marker_key = format!("retirements/{policy_id}/{backup_id}.json");

        let mut writer = TargetWriterGuard::acquire_adhoc(&store)?;
        if let Some(Value::Object(existing)) = store.read_json(&marker_key)? {
            if !retirement_marker_valid(&existing, &receipt_bytes, &commit) {
                writer.release();
                return Err(AppError::invalid_payload(
                    "existing retirement marker failed validation",
                ));
            }
        } else {
            let encoded = dumps_compact(&marker);
            let raw_value: Value =
                serde_json::from_str(&encoded).unwrap_or_else(|_| marker.clone());
            writer.assert_owned()?;
            store.put_json_if_absent(&marker_key, &raw_value)?;
        }
        writer.release();
        marker_committed = true;

        let _ = update_job_phase(&path, job_id, "retiring-ledger-copy", None, None, None)?;
        mark_copy_retired_in_ledger_and_index(
            &root, &target_id, &policy_id, &backup_id, &receipt, &commit, &marker,
        )?;

        let _ = update_job_phase(&path, job_id, "gc-pending", None, None, None)?;
        let _ = update_job_phase(&path, job_id, "gc-running", None, None, None)?;

        let retained = match collect_retained_keys_across_target(&store, &backup_id) {
            Ok(set) => set,
            Err(reason) => {
                let mut merged = sim.clone();
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert("retirementMarker".into(), marker.clone());
                }
                let _ = update_job_phase(
                    &path,
                    job_id,
                    "gc-reconciliation-required",
                    Some(&format!("gc-scan-indeterminate:{reason}")),
                    Some(0),
                    Some(&merged),
                )?;
                return Ok((-1, marker));
            }
        };

        let candidates = collect_receipt_payload_keys(&receipt);
        let mut reclaimed: i64 = 0;
        let mut writer_gc = TargetWriterGuard::acquire_adhoc(&store)?;
        for key in candidates {
            if retained.contains(&key) {
                continue;
            }
            if key.starts_with("receipts/") || key.starts_with("commits/") {
                continue;
            }
            let Ok(Some(meta)) = store.stat(&key) else {
                continue;
            };
            writer_gc.assert_owned()?;
            let expected_etag = (!meta.etag.is_empty()).then_some(meta.etag.as_str());
            if store.delete_if_match(&key, expected_etag)? {
                reclaimed = reclaimed.saturating_add(i64::try_from(meta.size).unwrap_or(0));
            }
        }
        writer_gc.release();
        Ok((reclaimed, marker))
    })();

    match exec_result {
        Ok((reclaimed, _)) if reclaimed < 0 => load_one(job_id)?.ok_or_else(server_error),
        Ok((reclaimed, marker)) => {
            let mut merged = sim;
            if let Some(obj) = merged.as_object_mut() {
                obj.insert("retirementMarker".into(), marker);
            }
            update_job_phase(
                &path,
                job_id,
                "reclaimed",
                None,
                Some(reclaimed),
                Some(&merged),
            )
        }
        Err(err) => {
            let next_phase = if marker_committed {
                "gc-pending"
            } else {
                "failed"
            };
            update_job_phase(
                &path,
                job_id,
                next_phase,
                Some(&err.message),
                None,
                Some(&sim),
            )
        }
    }
}

/// Process a bounded batch of non-terminal `copy_retirement_jobs` natively.
pub(crate) fn process_pending_retirements(limit: usize) -> usize {
    if !crate::may_write_native_store("backup_retirement_store") {
        return 0;
    }
    let Ok(jobs) = load_list(None, None, None) else {
        return 0;
    };
    let mut processed = 0usize;
    for job in jobs.into_iter().take(limit.clamp(1, 50)) {
        let phase = job.get("phase").and_then(Value::as_str).unwrap_or("");
        if TERMINAL_PHASES.contains(&phase) {
            continue;
        }
        if let Some(job_id) = job.get("jobId").and_then(Value::as_str) {
            if execute_copy_retirement_job(job_id).is_ok() {
                processed += 1;
            }
        }
    }
    processed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_iso_matches_known_unix_instants() {
        assert_eq!(utc_iso_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_iso_from_unix(86_400), "1970-01-02T00:00:00Z");
        assert_eq!(utc_iso_from_unix(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn ids_follow_python_str_or_strip_and_reason_does_not_strip() {
        let payload = json!({
            "policyId": "  pol  ",
            "backupId": 12,
            "targetId": false,
            "reason": "  keep  "
        });
        assert_eq!(required_id(&payload, "policyId"), "pol");
        assert_eq!(required_id(&payload, "backupId"), "12");
        assert_eq!(required_id(&payload, "targetId"), "");
        assert_eq!(reason_text(&payload), "  keep  ");
        assert_eq!(reason_text(&json!({})), "api-retirement-request");
        assert_eq!(
            reason_text(&json!({"reason": ""})),
            "api-retirement-request"
        );
    }
}

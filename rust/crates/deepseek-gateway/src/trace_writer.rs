//! Native SQLite trace writer for `.traces/traces.sqlite3` (`observability_trace_store`).
//!
//! Writes `trace_runs` and `trace_spans` directly under
//! `DEEPSEEK_RUNTIME_MODE=python_disabled` and `TRACE_ENABLED != false`, using the
//! exact schema and redaction contract shared with `skills/trace.rs` and read by
//! `trace_routes.rs`. Never creates `.traces/` or mutates SQLite in default mode.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use deepseek_policy::entropy::{Entropy, SystemEntropy};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::backup_catalog_routes::utc_iso_from_unix;
use crate::scheduler_routes::env_bool;

const MAX_INPUT_CHARS: usize = 4_000;
const MAX_OUTPUT_CHARS: usize = 8_000;

fn clip(value: &str, limit: usize) -> String {
    let count = value.chars().count();
    if count <= limit {
        value.to_string()
    } else {
        format!(
            "{}...[truncated {} chars]",
            value.chars().take(limit).collect::<String>(),
            count - limit
        )
    }
}

fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "apikey"
            | "api_key"
            | "authorization"
            | "tavilyapikey"
            | "tavily_api_key"
            | "token"
            | "auth_token"
            | "secret"
            | "passphrase"
            | "password"
            | "private_key"
            | "access_key"
            | "secret_key"
    )
}

pub(crate) fn sanitize_trace_value(value: &Value, limit: usize) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if sensitive_key(k) {
                            json!("[redacted]")
                        } else {
                            sanitize_trace_value(v, limit)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(items) => json!(
            items
                .iter()
                .take(100)
                .map(|item| sanitize_trace_value(item, limit))
                .collect::<Vec<_>>()
        ),
        Value::String(s) => Value::String(clip(s, limit)),
        _ => value.clone(),
    }
}

fn encode_json(value: &Value, limit: usize) -> String {
    deepseek_policy::python_json::dumps_default_separators(&sanitize_trace_value(value, limit))
}

fn open_trace_db(root: &Path) -> Option<Connection> {
    let dir = root.join(".traces");
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let conn = Connection::open(dir.join("traces.sqlite3")).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    if conn
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS trace_runs (
                 trace_id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 title TEXT NOT NULL,
                 status TEXT NOT NULL,
                 started_at TEXT NOT NULL,
                 started_epoch REAL NOT NULL,
                 completed_at TEXT NOT NULL,
                 completed_epoch REAL,
                 duration_ms INTEGER NOT NULL,
                 metadata TEXT NOT NULL,
                 error TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS trace_spans (
                 span_id TEXT PRIMARY KEY,
                 trace_id TEXT NOT NULL,
                 parent_span_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 status TEXT NOT NULL,
                 started_at TEXT NOT NULL,
                 started_epoch REAL NOT NULL,
                 completed_at TEXT NOT NULL,
                 completed_epoch REAL NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 input_json TEXT NOT NULL,
                 output_json TEXT NOT NULL,
                 usage_json TEXT NOT NULL,
                 diagnostics_json TEXT NOT NULL,
                 cache_hit_rate REAL NOT NULL,
                 total_tokens INTEGER NOT NULL,
                 error TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_trace_spans_trace ON trace_spans(trace_id, started_epoch);
             CREATE INDEX IF NOT EXISTS idx_trace_runs_started ON trace_runs(started_epoch);",
        )
        .is_err()
    {
        return None;
    }
    Some(conn)
}

pub(crate) struct TraceRecordInput<'a> {
    pub kind: &'a str,
    pub title: &'a str,
    pub status: &'a str,
    pub duration_ms: i64,
    pub metadata: &'a Value,
    pub span_name: &'a str,
    pub span_kind: &'a str,
    pub input: &'a Value,
    pub output: &'a Value,
    pub error: &'a str,
}

/// Readiness check for tracing in `python_disabled` mode.
/// Returns `(tracing_state, overall_status)` without mutating `.traces/`.
pub(crate) fn readyz_tracing_check(root: &Path) -> (&'static str, &'static str) {
    if !crate::may_write_native_store("observability_trace_store")
        || !env_bool("TRACE_ENABLED", true)
    {
        return ("disabled", "ready");
    }
    let db_path = root.join(".traces").join("traces.sqlite3");
    if !db_path.exists() {
        return ("ok", "ready");
    }
    if db_path.is_dir() {
        return ("degraded", "degraded");
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match Connection::open_with_flags(&db_path, flags)
        .and_then(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)))
    {
        Ok(_) => ("ok", "ready"),
        Err(_) => ("degraded", "degraded"),
    }
}

/// Record one completed run and root span when native mode owns `.traces/`.
/// Returns the written `trace_id` when persisted, or `None` when disabled or not owned.
pub(crate) fn record_complete_trace(root: &Path, entry: TraceRecordInput<'_>) -> Option<String> {
    record_complete_trace_if_allowed(
        root,
        entry,
        crate::may_write_native_store("observability_trace_store"),
        env_bool("TRACE_ENABLED", true),
    )
}

pub(crate) fn record_complete_trace_if_allowed(
    root: &Path,
    entry: TraceRecordInput<'_>,
    owned: bool,
    enabled: bool,
) -> Option<String> {
    if !owned || !enabled {
        return None;
    }
    write_trace(root, entry, new_trace_id()?)
}

fn new_trace_id() -> Option<String> {
    Some(format!("trace_{}", SystemEntropy.new_id().ok()?))
}

/// A streaming response sends its headers before the terminal usage is known.
/// Reserve the ID in memory only and commit the run and span together at the end.
pub(crate) fn reserve_trace_id() -> Option<String> {
    if !crate::may_write_native_store("observability_trace_store")
        || !env_bool("TRACE_ENABLED", true)
    {
        return None;
    }
    new_trace_id()
}

pub(crate) fn record_reserved_trace(
    root: &Path,
    entry: TraceRecordInput<'_>,
    trace_id: String,
) -> Option<String> {
    if !crate::may_write_native_store("observability_trace_store")
        || !env_bool("TRACE_ENABLED", true)
    {
        return None;
    }
    write_trace(root, entry, trace_id)
}

fn write_trace(root: &Path, entry: TraceRecordInput<'_>, trace_id: String) -> Option<String> {
    let span_id = format!("span_{}", SystemEntropy.new_id().ok()?);
    let now_dur = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let end_secs = now_dur.as_secs();
    let end_epoch = end_secs as f64 + (now_dur.subsec_millis() as f64 / 1000.0);
    let duration = entry.duration_ms.max(0);
    let start_epoch = (end_epoch - (duration as f64 / 1000.0)).max(0.0);
    let start_secs = start_epoch.floor() as u64;
    let started_iso = utc_iso_from_unix(start_secs);
    let completed_iso = utc_iso_from_unix(end_secs);

    let mut conn = open_trace_db(root)?;
    let tx = conn.transaction().ok()?;
    let clipped_title = clip(entry.title, 240);
    let clipped_error = clip(entry.error, MAX_OUTPUT_CHARS);
    let run_status = if entry.status.is_empty() {
        if entry.error.is_empty() {
            "completed"
        } else {
            "error"
        }
    } else {
        entry.status
    };
    let span_status = if entry.error.is_empty() && run_status != "failed" && run_status != "error" {
        "ok"
    } else {
        "error"
    };
    tx.execute(
        "INSERT INTO trace_runs (
            trace_id, kind, title, status, started_at, started_epoch,
            completed_at, completed_epoch, duration_ms, metadata, error
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            trace_id,
            entry.kind,
            clipped_title,
            run_status,
            started_iso,
            start_epoch,
            completed_iso,
            end_epoch,
            duration,
            encode_json(entry.metadata, MAX_INPUT_CHARS),
            clipped_error,
        ],
    )
    .ok()?;
    let usage = entry.output.get("usage").filter(|v| v.is_object());
    let total_tokens = usage.map_or(0, |value| {
        use deepseek_policy::budget_manager::usage_int;
        let total = usage_int(value, &["total_tokens", "totalTokens"]);
        if total > 0 {
            total
        } else {
            usage_int(value, &["prompt_tokens", "promptTokens", "input_tokens"]).saturating_add(
                usage_int(
                    value,
                    &["completion_tokens", "completionTokens", "output_tokens"],
                ),
            )
        }
    });
    let hit = entry.metadata.get("semanticCacheHit") == Some(&Value::Bool(true));
    tx.execute(
        "INSERT INTO trace_spans (
            span_id, trace_id, parent_span_id, name, kind, status,
            started_at, started_epoch, completed_at, completed_epoch,
            duration_ms, input_json, output_json, usage_json, diagnostics_json,
            cache_hit_rate, total_tokens, error
         ) VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, '{}', ?14, ?15, ?16)",
        params![
            span_id,
            trace_id,
            entry.span_name,
            entry.span_kind,
            span_status,
            started_iso,
            start_epoch,
            completed_iso,
            end_epoch,
            duration,
            encode_json(entry.input, MAX_INPUT_CHARS),
            encode_json(entry.output, MAX_OUTPUT_CHARS),
            usage.map_or_else(|| "{}".to_string(), |value| encode_json(value, MAX_INPUT_CHARS)),
            if hit { 1.0 } else { 0.0 },
            total_tokens,
            clipped_error,
        ],
    )
    .ok()?;
    tx.commit().ok()?;
    Some(trace_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_or_disabled_mode_never_creates_traces_dir() {
        let root = tempfile::tempdir().unwrap();
        let entry = TraceRecordInput {
            kind: "chat",
            title: "chat:deepseek-chat",
            status: "completed",
            duration_ms: 12,
            metadata: &json!({"model": "deepseek-chat"}),
            span_name: "chat.completions",
            span_kind: "llm",
            input: &json!({"model": "deepseek-chat"}),
            output: &json!({"ok": true}),
            error: "",
        };
        assert!(record_complete_trace_if_allowed(root.path(), entry, false, true).is_none());
        assert!(!root.path().join(".traces").exists());

        let disabled_entry = TraceRecordInput {
            kind: "chat",
            title: "chat:deepseek-chat",
            status: "completed",
            duration_ms: 12,
            metadata: &json!({}),
            span_name: "chat.completions",
            span_kind: "llm",
            input: &json!({}),
            output: &json!({}),
            error: "",
        };
        assert!(
            record_complete_trace_if_allowed(root.path(), disabled_entry, true, false).is_none()
        );
        assert!(!root.path().join(".traces").exists());
    }

    #[test]
    fn records_redacted_trace_run_and_span_under_owned_mode() {
        let root = tempfile::tempdir().unwrap();
        let big = "x".repeat(MAX_INPUT_CHARS + 50);
        let trace_id = record_complete_trace_if_allowed(
            root.path(),
            TraceRecordInput {
                kind: "a2a",
                title: "a2a:planner",
                status: "",
                duration_ms: 45,
                metadata: &json!({"token": "secret-tok", "agentId": "planner"}),
                span_name: "a2a.execute",
                span_kind: "agent",
                input: &json!({"apiKey": "sk-123", "prompt": big}),
                output: &json!({"authorization": "Bearer xyz", "reply": "done"}),
                error: "upstream timeout",
            },
            true,
            true,
        )
        .expect("trace_id");
        assert!(trace_id.starts_with("trace_"));

        let conn = Connection::open(root.path().join(".traces").join("traces.sqlite3")).unwrap();
        let (kind, status, metadata, err): (String, String, String, String) = conn
            .query_row(
                "SELECT kind, status, metadata, error FROM trace_runs WHERE trace_id = ?1",
                [&trace_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(kind, "a2a");
        assert_eq!(status, "error");
        assert!(metadata.contains("[redacted]"));
        assert!(!metadata.contains("secret-tok"));
        assert_eq!(err, "upstream timeout");

        let (span_status, input_json, output_json): (String, String, String) = conn
            .query_row(
                "SELECT status, input_json, output_json FROM trace_spans WHERE trace_id = ?1",
                [&trace_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(span_status, "error");
        assert!(input_json.contains("[redacted]"));
        assert!(!input_json.contains("sk-123"));
        assert!(input_json.contains("...[truncated 50 chars]"));
        assert!(output_json.contains("[redacted]"));
        assert!(!output_json.contains("Bearer xyz"));
    }
}

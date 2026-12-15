//! Durable SQLite effect journal for OS-sandboxed command executions (`sandbox_effects`).
//!
//! Enforces `actionId + executionEpoch` monotonicity, idempotent replay of confirmed
//! operations, and fail-closed `EFFECT_UNKNOWN` settlement across worker crashes.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SandboxJournalStatus {
    Reserved,
    Executing,
    Confirmed,
    Failed,
    TimedOut,
    Cancelled,
    EffectUnknown,
    Rejected,
}

impl SandboxJournalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "RESERVED",
            Self::Executing => "EXECUTING",
            Self::Confirmed => "CONFIRMED",
            Self::Failed => "FAILED",
            Self::TimedOut => "TIMED_OUT",
            Self::Cancelled => "CANCELLED",
            Self::EffectUnknown => "EFFECT_UNKNOWN",
            Self::Rejected => "REJECTED",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "RESERVED" => Self::Reserved,
            "EXECUTING" => Self::Executing,
            "CONFIRMED" => Self::Confirmed,
            "FAILED" => Self::Failed,
            "TIMED_OUT" => Self::TimedOut,
            "CANCELLED" => Self::Cancelled,
            "REJECTED" => Self::Rejected,
            _ => Self::EffectUnknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SandboxEffectState {
    NotApplied,
    Applied,
    Unknown,
}

impl SandboxEffectState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApplied => "NOT_APPLIED",
            Self::Applied => "APPLIED",
            Self::Unknown => "UNKNOWN",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "NOT_APPLIED" => Self::NotApplied,
            "APPLIED" => Self::Applied,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEffectRecord {
    pub operation_id: String,
    pub action_id: String,
    pub execution_epoch: u64,
    pub run_id: String,
    pub spec_digest: String,
    pub backend: String,
    pub status: SandboxJournalStatus,
    pub effect_state: SandboxEffectState,
    pub exit_code: i32,
    pub stdout_text: String,
    pub stderr_text: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
    pub redacted_hits: u32,
    pub error_code: String,
    pub error_message: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveOutcome {
    /// Fresh execution permitted; row is now marked EXECUTING.
    ExecuteFresh,
    /// Exact operation was already confirmed; return cached receipt without re-running.
    AlreadyConfirmed(Box<SandboxEffectRecord>),
    /// Ambiguous or crashed prior execution; fail closed and block blind retry.
    EffectUnknownBlocked(Box<SandboxEffectRecord>),
    /// Operation ID reused with conflicting fence or spec digest.
    OperationMismatch(String),
    /// Caller presented an epoch older than the highest observed epoch for this action_id.
    StaleEpoch { observed: u64, requested: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxJournalError {
    pub code: &'static str,
    pub message: String,
}

impl SandboxJournalError {
    fn io(message: impl Into<String>) -> Self {
        Self {
            code: "SANDBOX_JOURNAL_IO",
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SandboxJournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SandboxJournalError {}

pub struct SandboxJournal {
    conn: Connection,
}

impl SandboxJournal {
    pub fn open(state_root: &Path) -> Result<Self, SandboxJournalError> {
        std::fs::create_dir_all(state_root)
            .map_err(|err| SandboxJournalError::io(format!("create state root failed: {err}")))?;
        let db_path = state_root.join("sandbox-effects.sqlite3");
        let conn = Connection::open(&db_path).map_err(|err| {
            SandboxJournalError::io(format!("open sandbox journal failed: {err}"))
        })?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, SandboxJournalError> {
        let conn = Connection::open_in_memory().map_err(|err| {
            SandboxJournalError::io(format!("open in-memory journal failed: {err}"))
        })?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, SandboxJournalError> {
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS sandbox_action_epochs (
                 action_id TEXT PRIMARY KEY,
                 max_epoch INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sandbox_effects (
                 operation_id TEXT PRIMARY KEY,
                 action_id TEXT NOT NULL,
                 execution_epoch INTEGER NOT NULL,
                 run_id TEXT NOT NULL,
                 spec_digest TEXT NOT NULL,
                 backend TEXT NOT NULL,
                 status TEXT NOT NULL,
                 effect_state TEXT NOT NULL,
                 exit_code INTEGER NOT NULL,
                 stdout_text TEXT NOT NULL,
                 stderr_text TEXT NOT NULL,
                 stdout_truncated INTEGER NOT NULL,
                 stderr_truncated INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 stdout_sha256 TEXT NOT NULL,
                 stderr_sha256 TEXT NOT NULL,
                 redacted_hits INTEGER NOT NULL,
                 error_code TEXT NOT NULL,
                 error_message TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_sandbox_effects_action
                 ON sandbox_effects(action_id, execution_epoch);",
        )
        .map_err(|err| {
            SandboxJournalError::io(format!("init sandbox journal schema failed: {err}"))
        })?;

        let mut journal = Self { conn };
        // Any row left in RESERVED/EXECUTING across a process restart had an unconfirmed
        // outcome and must fail closed as EFFECT_UNKNOWN.
        journal.recover_in_flight_as_unknown()?;
        Ok(journal)
    }

    /// Transitions any in-flight RESERVED/EXECUTING rows to EFFECT_UNKNOWN on recovery.
    pub fn recover_in_flight_as_unknown(&mut self) -> Result<usize, SandboxJournalError> {
        let now = unix_now();
        let updated = self
            .conn
            .execute(
                "UPDATE sandbox_effects
                 SET status = 'EFFECT_UNKNOWN',
                     effect_state = 'UNKNOWN',
                     error_code = 'SANDBOX_PROCESS_INTERRUPTED',
                     error_message = 'worker restarted while sandbox execution was in flight',
                     updated_at = ?1
                 WHERE status IN ('RESERVED', 'EXECUTING')",
                params![now],
            )
            .map_err(|err| SandboxJournalError::io(format!("recover in-flight failed: {err}")))?;
        Ok(updated)
    }

    /// Reserves a fenced sandbox operation atomically, enforcing epoch monotonicity,
    /// idempotent replay for confirmed ops, and EFFECT_UNKNOWN retry refusal.
    pub fn reserve_execution(
        &mut self,
        operation_id: &str,
        action_id: &str,
        execution_epoch: u64,
        run_id: &str,
        spec_digest: &str,
        backend: &str,
    ) -> Result<ReserveOutcome, SandboxJournalError> {
        let now = unix_now();
        let tx = self
            .conn
            .transaction()
            .map_err(|err| SandboxJournalError::io(format!("begin tx failed: {err}")))?;

        let existing: Option<SandboxEffectRecord> = tx
            .query_row(
                "SELECT operation_id, action_id, execution_epoch, run_id, spec_digest, backend,
                        status, effect_state, exit_code, stdout_text, stderr_text,
                        stdout_truncated, stderr_truncated, duration_ms, stdout_sha256,
                        stderr_sha256, redacted_hits, error_code, error_message,
                        created_at, updated_at
                 FROM sandbox_effects WHERE operation_id = ?1",
                params![operation_id],
                row_to_record,
            )
            .optional()
            .map_err(|err| SandboxJournalError::io(format!("query existing op failed: {err}")))?;

        if let Some(record) = existing {
            if record.action_id != action_id
                || record.execution_epoch != execution_epoch
                || record.spec_digest != spec_digest
            {
                return Ok(ReserveOutcome::OperationMismatch(format!(
                    "operation_id '{operation_id}' already bound to different fence or spec"
                )));
            }
            return match record.status {
                SandboxJournalStatus::Confirmed => {
                    Ok(ReserveOutcome::AlreadyConfirmed(Box::new(record)))
                }
                SandboxJournalStatus::EffectUnknown
                | SandboxJournalStatus::Executing
                | SandboxJournalStatus::Reserved => {
                    Ok(ReserveOutcome::EffectUnknownBlocked(Box::new(record)))
                }
                SandboxJournalStatus::Failed
                | SandboxJournalStatus::TimedOut
                | SandboxJournalStatus::Cancelled
                | SandboxJournalStatus::Rejected => {
                    // Terminal non-confirmed records are also retained; caller must issue a
                    // fresh operation_id under a valid epoch to re-attempt after explicit failure.
                    Ok(ReserveOutcome::AlreadyConfirmed(Box::new(record)))
                }
            };
        }

        let max_epoch: Option<i64> = tx
            .query_row(
                "SELECT max_epoch FROM sandbox_action_epochs WHERE action_id = ?1",
                params![action_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| SandboxJournalError::io(format!("read epoch failed: {err}")))?;

        if let Some(observed) = max_epoch {
            let observed_u64 = observed.max(0) as u64;
            if execution_epoch < observed_u64 {
                return Ok(ReserveOutcome::StaleEpoch {
                    observed: observed_u64,
                    requested: execution_epoch,
                });
            }
        }

        tx.execute(
            "INSERT INTO sandbox_action_epochs(action_id, max_epoch, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(action_id) DO UPDATE SET
                 max_epoch = MAX(max_epoch, excluded.max_epoch),
                 updated_at = excluded.updated_at",
            params![action_id, execution_epoch as i64, now],
        )
        .map_err(|err| SandboxJournalError::io(format!("update epoch failed: {err}")))?;

        tx.execute(
            "INSERT INTO sandbox_effects(
                operation_id, action_id, execution_epoch, run_id, spec_digest, backend,
                status, effect_state, exit_code, stdout_text, stderr_text,
                stdout_truncated, stderr_truncated, duration_ms, stdout_sha256,
                stderr_sha256, redacted_hits, error_code, error_message,
                created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                'EXECUTING', 'UNKNOWN', -1, '', '',
                0, 0, 0, '', '', 0, '', '', ?7, ?7
             )",
            params![
                operation_id,
                action_id,
                execution_epoch as i64,
                run_id,
                spec_digest,
                backend,
                now,
            ],
        )
        .map_err(|err| SandboxJournalError::io(format!("insert executing op failed: {err}")))?;

        tx.commit()
            .map_err(|err| SandboxJournalError::io(format!("commit reserve failed: {err}")))?;
        Ok(ReserveOutcome::ExecuteFresh)
    }

    /// Commits the terminal state of a reserved sandbox execution.
    pub fn settle_execution(
        &mut self,
        record: &SandboxEffectRecord,
    ) -> Result<(), SandboxJournalError> {
        let now = unix_now();
        self.conn
            .execute(
                "UPDATE sandbox_effects
                 SET backend = ?1,
                     status = ?2,
                     effect_state = ?3,
                     exit_code = ?4,
                     stdout_text = ?5,
                     stderr_text = ?6,
                     stdout_truncated = ?7,
                     stderr_truncated = ?8,
                     duration_ms = ?9,
                     stdout_sha256 = ?10,
                     stderr_sha256 = ?11,
                     redacted_hits = ?12,
                     error_code = ?13,
                     error_message = ?14,
                     updated_at = ?15
                 WHERE operation_id = ?16",
                params![
                    record.backend,
                    record.status.as_str(),
                    record.effect_state.as_str(),
                    record.exit_code,
                    record.stdout_text,
                    record.stderr_text,
                    i32::from(record.stdout_truncated),
                    i32::from(record.stderr_truncated),
                    record.duration_ms as i64,
                    record.stdout_sha256,
                    record.stderr_sha256,
                    i64::from(record.redacted_hits),
                    record.error_code,
                    record.error_message,
                    now,
                    record.operation_id,
                ],
            )
            .map_err(|err| {
                SandboxJournalError::io(format!("settle sandbox effect failed: {err}"))
            })?;
        Ok(())
    }

    pub fn query_operation(
        &self,
        operation_id: &str,
    ) -> Result<Option<SandboxEffectRecord>, SandboxJournalError> {
        self.conn
            .query_row(
                "SELECT operation_id, action_id, execution_epoch, run_id, spec_digest, backend,
                        status, effect_state, exit_code, stdout_text, stderr_text,
                        stdout_truncated, stderr_truncated, duration_ms, stdout_sha256,
                        stderr_sha256, redacted_hits, error_code, error_message,
                        created_at, updated_at
                 FROM sandbox_effects WHERE operation_id = ?1",
                params![operation_id],
                row_to_record,
            )
            .optional()
            .map_err(|err| SandboxJournalError::io(format!("query sandbox op failed: {err}")))
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SandboxEffectRecord> {
    let status_str: String = row.get(6)?;
    let effect_str: String = row.get(7)?;
    Ok(SandboxEffectRecord {
        operation_id: row.get(0)?,
        action_id: row.get(1)?,
        execution_epoch: row.get::<_, i64>(2)?.max(0) as u64,
        run_id: row.get(3)?,
        spec_digest: row.get(4)?,
        backend: row.get(5)?,
        status: SandboxJournalStatus::from_db(&status_str),
        effect_state: SandboxEffectState::from_db(&effect_str),
        exit_code: row.get(8)?,
        stdout_text: row.get(9)?,
        stderr_text: row.get(10)?,
        stdout_truncated: row.get::<_, i32>(11)? != 0,
        stderr_truncated: row.get::<_, i32>(12)? != 0,
        duration_ms: row.get::<_, i64>(13)?.max(0) as u64,
        stdout_sha256: row.get(14)?,
        stderr_sha256: row.get(15)?,
        redacted_hits: row.get::<_, i64>(16)?.max(0) as u32,
        error_code: row.get(17)?,
        error_message: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_idempotency_stale_epoch_and_crash_recovery_effect_unknown() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut journal = SandboxJournal::open(dir.path()).unwrap();
            assert_eq!(
                journal
                    .reserve_execution("op-1", "act-1", 2, "run-1", "digest-a", "linux_landlock")
                    .unwrap(),
                ReserveOutcome::ExecuteFresh
            );
            // Leave op-1 in EXECUTING and reopen -> simulates worker crash!
        }
        let mut recovered = SandboxJournal::open(dir.path()).unwrap();
        let row = recovered.query_operation("op-1").unwrap().unwrap();
        assert_eq!(row.status, SandboxJournalStatus::EffectUnknown);
        assert_eq!(row.effect_state, SandboxEffectState::Unknown);

        // Retrying op-1 must fail closed as EffectUnknownBlocked.
        assert!(matches!(
            recovered
                .reserve_execution("op-1", "act-1", 2, "run-1", "digest-a", "linux_landlock")
                .unwrap(),
            ReserveOutcome::EffectUnknownBlocked(_)
        ));

        // Stale epoch for act-1 (1 < 2) must be rejected.
        assert_eq!(
            recovered
                .reserve_execution(
                    "op-stale",
                    "act-1",
                    1,
                    "run-1",
                    "digest-b",
                    "linux_landlock"
                )
                .unwrap(),
            ReserveOutcome::StaleEpoch {
                observed: 2,
                requested: 1
            }
        );

        // Confirmed op-2 replays idempotently without re-executing.
        assert_eq!(
            recovered
                .reserve_execution("op-2", "act-1", 3, "run-1", "digest-c", "linux_landlock")
                .unwrap(),
            ReserveOutcome::ExecuteFresh
        );
        let mut confirmed = recovered.query_operation("op-2").unwrap().unwrap();
        confirmed.status = SandboxJournalStatus::Confirmed;
        confirmed.effect_state = SandboxEffectState::Applied;
        confirmed.exit_code = 0;
        confirmed.stdout_text = "ok\n".to_string();
        recovered.settle_execution(&confirmed).unwrap();

        match recovered
            .reserve_execution("op-2", "act-1", 3, "run-1", "digest-c", "linux_landlock")
            .unwrap()
        {
            ReserveOutcome::AlreadyConfirmed(rec) => assert_eq!(rec.stdout_text, "ok\n"),
            other => panic!("expected AlreadyConfirmed, got {other:?}"),
        }

        // Same op-2 with different spec digest is rejected as OperationMismatch.
        assert!(matches!(
            recovered
                .reserve_execution(
                    "op-2",
                    "act-1",
                    3,
                    "run-1",
                    "digest-tampered",
                    "linux_landlock"
                )
                .unwrap(),
            ReserveOutcome::OperationMismatch(_)
        ));
    }
}

//! Durable federated transfer journal (`federation_transfer.sqlite3`) and
//! transfer identity / reconciliation helpers.

use std::path::{Path, PathBuf};

use deepseek_federation::attestation::derive_transfer_id;
use deepseek_federation::validate_fleet_identity;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use super::{
    FederationNodeError, canonical_digest, canonical_json, format_utc_ts, open_sqlite,
    parse_utc_ts, validate_control, validate_fleet, validate_typed_digest,
};

pub struct TransferMetadata<'a> {
    pub transfer_id: &'a str,
    pub source_fleet_id: &'a str,
    pub destination_fleet_id: &'a str,
    pub policy_id: &'a str,
    pub backup_id: &'a str,
    pub object_set_digest: &'a str,
}

pub const TRANSFER_JOURNAL_RECORD_SCHEMA: &str = "federated-transfer-journal-record-v1";
pub const TRANSFER_JOURNAL_EVENT_SCHEMA: &str = "federated-transfer-journal-event-v1";
pub const TRANSFER_STATE_PAYLOAD_SCHEMA: &str = "federated-transfer-state-v1";
pub const TRANSFER_IDENTITY_BINDING_SCHEMA: &str = "federated-transfer-binding-v1";
pub const TRANSFER_RECONCILIATION_SCHEMA: &str = "federated-transfer-reconciliation-v1";

pub const ROLE_SENDER: &str = "SENDER";
pub const ROLE_RECEIVER: &str = "RECEIVER";

pub const STATE_PROPOSED: &str = "PROPOSED";
pub const STATE_GRANT_REQUESTED: &str = "GRANT_REQUESTED";
pub const STATE_GRANT_VERIFIED: &str = "GRANT_VERIFIED";
pub const STATE_TRANSFERRING: &str = "TRANSFERRING";
pub const STATE_REMOTE_VERIFYING: &str = "REMOTE_VERIFYING";
pub const STATE_REMOTE_COMMITTED: &str = "REMOTE_COMMITTED";
pub const STATE_LOCAL_RECORDED: &str = "LOCAL_RECORDED";
pub const STATE_SUCCEEDED: &str = "SUCCEEDED";

pub const TRANSFER_STATES: [&str; 8] = [
    STATE_PROPOSED,
    STATE_GRANT_REQUESTED,
    STATE_GRANT_VERIFIED,
    STATE_TRANSFERRING,
    STATE_REMOTE_VERIFYING,
    STATE_REMOTE_COMMITTED,
    STATE_LOCAL_RECORDED,
    STATE_SUCCEEDED,
];

const MAX_STATE_DETAILS_BYTES: usize = 64 * 1024;

const CREATE_JOURNAL_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_transfer_journal_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    local_fleet_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_TRANSFERS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_transfers (
    transfer_id TEXT PRIMARY KEY,
    identity_digest TEXT NOT NULL,
    local_fleet_id TEXT NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('SENDER', 'RECEIVER')),
    source_fleet_id TEXT NOT NULL,
    destination_fleet_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    backup_id TEXT NOT NULL,
    object_set_digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN (
        'PROPOSED', 'GRANT_REQUESTED', 'GRANT_VERIFIED', 'TRANSFERRING',
        'REMOTE_VERIFYING', 'REMOTE_COMMITTED', 'LOCAL_RECORDED', 'SUCCEEDED'
    )),
    state_payload_digest TEXT NOT NULL,
    state_payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1)
)";

const CREATE_TRANSFER_EVENTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_transfer_events (
    event_sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    transfer_id TEXT NOT NULL,
    previous_state TEXT,
    next_state TEXT NOT NULL,
    state_payload_digest TEXT NOT NULL,
    state_payload_json TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    FOREIGN KEY(transfer_id) REFERENCES federation_transfers(transfer_id)
)";

const CREATE_TRANSFER_EVENTS_INDEX_SQL: &str = "
CREATE UNIQUE INDEX IF NOT EXISTS idx_federation_transfer_events_revision
ON federation_transfer_events(transfer_id, revision)";

#[derive(Debug, Clone)]
pub struct FederatedTransferJournal {
    db_path: PathBuf,
    local_identity: Value,
}

impl FederatedTransferJournal {
    pub fn open(db_path: &Path, local_identity: Value) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&local_identity)?;
        let journal = Self {
            db_path: db_path.to_path_buf(),
            local_identity,
        };
        journal.ensure_schema()?;
        journal.bind_identity()?;
        Ok(journal)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn local_identity(&self) -> &Value {
        &self.local_identity
    }

    pub fn local_fleet_id(&self) -> &str {
        self.local_identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn connect(&self) -> Result<Connection, FederationNodeError> {
        open_sqlite(&self.db_path, "FEDERATION_TRANSFER_JOURNAL_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_JOURNAL_IDENTITY_SQL};
             {CREATE_TRANSFERS_SQL};
             {CREATE_TRANSFER_EVENTS_SQL};
             {CREATE_TRANSFER_EVENTS_INDEX_SQL};"
        ))
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })
    }

    fn bind_identity(&self) -> Result<(), FederationNodeError> {
        let identity_json = canonical_json(
            &self.local_identity,
            "FEDERATION_TRANSFER_CANONICAL_PAYLOAD_INVALID",
        )?;
        let identity_digest = typed_sha256_bytes(identity_json.as_bytes());
        let fleet_id = self.local_fleet_id().to_string();
        let root_fp = self
            .local_identity
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let now_iso = super::now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let existing: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT local_fleet_id, root_fingerprint, identity_digest, identity_json
                 FROM federation_transfer_journal_identity WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_transfer_journal_identity (
                        singleton, local_fleet_id, root_fingerprint,
                        identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                    params![fleet_id, root_fp, identity_digest, identity_json, now_iso],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                        e.to_string(),
                    )
                })?;
            }
            Some((ex_fleet, ex_fp, ex_dig, ex_json)) => {
                if ex_fleet != fleet_id
                    || ex_fp != root_fp
                    || ex_dig != identity_digest
                    || ex_json != identity_json
                {
                    return Err(FederationNodeError::new(
                        "FEDERATION_TRANSFER_JOURNAL_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn propose_transfer(
        &self,
        source_fleet_id: &str,
        destination_fleet_id: &str,
        policy_id: &str,
        backup_id: &str,
        object_set_digest: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let local_fleet = self.local_fleet_id();
        if source_fleet_id != local_fleet {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_ROLE_MISMATCH",
            ));
        }
        let transfer_id = derive_transfer_id(
            source_fleet_id,
            destination_fleet_id,
            backup_id,
            object_set_digest,
        )?;
        self.create_or_resume(
            &transfer_id,
            ROLE_SENDER,
            source_fleet_id,
            destination_fleet_id,
            policy_id,
            backup_id,
            object_set_digest,
            now_ts,
        )
    }

    pub fn accept_or_resume_transfer(
        &self,
        meta: &TransferMetadata<'_>,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let local_fleet = self.local_fleet_id();
        if meta.destination_fleet_id != local_fleet {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_ROLE_MISMATCH",
            ));
        }
        let expected_id = derive_transfer_id(
            meta.source_fleet_id,
            meta.destination_fleet_id,
            meta.backup_id,
            meta.object_set_digest,
        )?;
        if meta.transfer_id != expected_id {
            return Err(FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"));
        }
        self.create_or_resume(
            meta.transfer_id,
            ROLE_RECEIVER,
            meta.source_fleet_id,
            meta.destination_fleet_id,
            meta.policy_id,
            meta.backup_id,
            meta.object_set_digest,
            now_ts,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_or_resume(
        &self,
        transfer_id: &str,
        role: &str,
        source_fleet_id: &str,
        destination_fleet_id: &str,
        policy_id: &str,
        backup_id: &str,
        object_set_digest: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let policy = validate_control(
            Some(&Value::String(policy_id.to_string())),
            "FEDERATION_TRANSFER_POLICY_ID_INVALID",
        )?;
        let backup = validate_control(
            Some(&Value::String(backup_id.to_string())),
            "FEDERATION_TRANSFER_BACKUP_ID_INVALID",
        )?;
        let source = validate_fleet(
            Some(&Value::String(source_fleet_id.to_string())),
            "FEDERATION_TRANSFER_FLEET_ID_INVALID",
        )?;
        let dest = validate_fleet(
            Some(&Value::String(destination_fleet_id.to_string())),
            "FEDERATION_TRANSFER_FLEET_ID_INVALID",
        )?;
        if source == dest {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_REFLECTION_REJECTED",
            ));
        }
        let digest = validate_typed_digest(
            Some(&Value::String(object_set_digest.to_string())),
            "FEDERATION_TRANSFER_OBJECT_SET_DIGEST_INVALID",
        )?;
        let timestamp = format_utc_ts(now_ts, "FEDERATION_TRANSFER_TIMESTAMP_INVALID")?;

        let identity_digest = transfer_identity_binding_digest(
            transfer_id,
            &source,
            &dest,
            &policy,
            &backup,
            &digest,
            "FEDERATION_TRANSFER_CANONICAL_PAYLOAD_INVALID",
        )?;
        let details = json!({
            "identityDigest": identity_digest,
        });
        let (state_payload_json, state_payload_digest) =
            build_state_payload(transfer_id, STATE_PROPOSED, &details)?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        if let Some(existing) = read_transfer_row(&tx, transfer_id)? {
            let ex_dig = existing
                .get("identityDigest")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if ex_dig != identity_digest {
                return Err(FederationNodeError::new(
                    "FEDERATION_TRANSFER_IDENTITY_CONFLICT",
                ));
            }
            for (field, val) in [
                ("role", role),
                ("localFleetId", self.local_fleet_id()),
                ("sourceFleetId", source.as_str()),
                ("destinationFleetId", dest.as_str()),
                ("policyId", policy.as_str()),
                ("backupId", backup.as_str()),
                ("objectSetDigest", digest.as_str()),
            ] {
                if existing.get(field).and_then(Value::as_str) != Some(val) {
                    return Err(FederationNodeError::new(
                        "FEDERATION_TRANSFER_IDENTITY_CONFLICT",
                    ));
                }
            }
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO federation_transfers (
                transfer_id, identity_digest, local_fleet_id, role,
                source_fleet_id, destination_fleet_id, policy_id, backup_id,
                object_set_digest, state, state_payload_digest, state_payload_json,
                created_at, updated_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, 1)",
            params![
                transfer_id,
                identity_digest,
                self.local_fleet_id(),
                role,
                source,
                dest,
                policy,
                backup,
                digest,
                STATE_PROPOSED,
                state_payload_digest,
                state_payload_json,
                timestamp,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;

        tx.execute(
            "INSERT INTO federation_transfer_events (
                transfer_id, previous_state, next_state,
                state_payload_digest, state_payload_json, occurred_at, revision
             ) VALUES (?1, NULL, ?2, ?3, ?4, ?5, 1)",
            params![
                transfer_id,
                STATE_PROPOSED,
                state_payload_digest,
                state_payload_json,
                timestamp,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;

        let record = read_transfer_row(&tx, transfer_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn advance_transfer(
        &self,
        transfer_id: &str,
        expected_revision: u64,
        next_state: &str,
        details: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let transfer = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let target_idx = state_index(next_state)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_STATE_INVALID"))?;
        if !details.is_object() {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_STATE_DETAILS_INVALID",
            ));
        }
        let details_json =
            canonical_json(details, "FEDERATION_TRANSFER_CANONICAL_PAYLOAD_INVALID")?;
        if details_json.len() > MAX_STATE_DETAILS_BYTES {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_STATE_DETAILS_TOO_LARGE",
            ));
        }
        let timestamp = format_utc_ts(now_ts, "FEDERATION_TRANSFER_TIMESTAMP_INVALID")?;
        let (payload_json, payload_digest) = build_state_payload(&transfer, next_state, details)?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let existing = read_transfer_row(&tx, &transfer)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        let cur_state = existing
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cur_rev = existing
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cur_idx = state_index(&cur_state)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_STATE_INVALID"))?;

        if cur_state == next_state {
            if existing
                .get("statePayloadDigest")
                .and_then(Value::as_str)
                .unwrap_or_default()
                == payload_digest
            {
                return Ok(existing);
            }
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_TRANSITION_INVALID",
            ));
        }
        if cur_rev != expected_revision {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_REVISION_CONFLICT",
            ));
        }
        if target_idx != cur_idx + 1 {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_TRANSITION_INVALID",
            ));
        }
        let updated_ts = parse_utc_ts(
            existing.get("updatedAt"),
            "FEDERATION_TRANSFER_TIMESTAMP_INVALID",
        )?;
        if now_ts < updated_ts {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_TIMESTAMP_REGRESSION",
            ));
        }

        let next_rev = cur_rev + 1;
        let rows = tx
            .execute(
                "UPDATE federation_transfers
                 SET state = ?1, state_payload_digest = ?2, state_payload_json = ?3,
                     updated_at = ?4, revision = ?5
                 WHERE transfer_id = ?6 AND revision = ?7 AND state = ?8",
                params![
                    next_state,
                    payload_digest,
                    payload_json,
                    timestamp,
                    next_rev as i64,
                    transfer,
                    cur_rev as i64,
                    cur_state,
                ],
            )
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        if rows != 1 {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_REVISION_CONFLICT",
            ));
        }
        tx.execute(
            "INSERT INTO federation_transfer_events (
                transfer_id, previous_state, next_state,
                state_payload_digest, state_payload_json, occurred_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                transfer,
                cur_state,
                next_state,
                payload_digest,
                payload_json,
                timestamp,
                next_rev as i64,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;
        let updated = read_transfer_row(&tx, &transfer)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;
        Ok(updated)
    }

    pub fn get_transfer(&self, transfer_id: &str) -> Result<Option<Value>, FederationNodeError> {
        let id = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let conn = self.connect()?;
        read_transfer_row(&conn, &id)
    }

    pub fn list_transfer_events(
        &self,
        transfer_id: &str,
    ) -> Result<Vec<Value>, FederationNodeError> {
        let id = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT event_sequence, transfer_id, previous_state, next_state,
                        state_payload_digest, state_payload_json, occurred_at, revision
                 FROM federation_transfer_events
                 WHERE transfer_id = ?1 ORDER BY event_sequence",
            )
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let rows = stmt
            .query_map(params![id], |row| {
                let seq: i64 = row.get(0)?;
                let tid: String = row.get(1)?;
                let prev: Option<String> = row.get(2)?;
                let next: String = row.get(3)?;
                let pdig: String = row.get(4)?;
                let pjson: String = row.get(5)?;
                let occ: String = row.get(6)?;
                let rev: i64 = row.get(7)?;
                Ok((seq, tid, prev, next, pdig, pjson, occ, rev))
            })
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let mut events = Vec::new();
        for item in rows {
            let (seq, tid, prev, next, pdig, pjson, occ, rev) = item.map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_TRANSFER_JOURNAL_DB_ERROR",
                    e.to_string(),
                )
            })?;
            let state_details = extract_verified_state_details(&pjson, &pdig, &tid, &next)?;
            events.push(json!({
                "schema": TRANSFER_JOURNAL_EVENT_SCHEMA,
                "sequence": seq,
                "transferId": tid,
                "previousState": prev,
                "nextState": next,
                "stateDetails": state_details,
                "statePayloadDigest": pdig,
                "occurredAt": occ,
                "revision": rev,
            }));
        }
        Ok(events)
    }

    pub fn reconcile_transfer(
        &self,
        meta: &TransferMetadata<'_>,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let reconciled_at = format_utc_ts(now_ts, "FEDERATION_TRANSFER_TIMESTAMP_INVALID")?;
        let transfer = validate_typed_digest(
            Some(&Value::String(meta.transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let policy = validate_control(
            Some(&Value::String(meta.policy_id.to_string())),
            "FEDERATION_TRANSFER_POLICY_ID_INVALID",
        )?;
        let expected_transfer = derive_transfer_id(
            meta.source_fleet_id,
            meta.destination_fleet_id,
            meta.backup_id,
            meta.object_set_digest,
        )?;
        let Some(existing) = self.get_transfer(&transfer)? else {
            if transfer != expected_transfer {
                return Err(FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"));
            }
            return Ok(json!({
                "schema": TRANSFER_RECONCILIATION_SCHEMA,
                "transferId": transfer,
                "status": "NOT_FOUND",
                "state": Value::Null,
                "revision": Value::Null,
                "role": Value::Null,
                "identityDigest": Value::Null,
                "recordDigest": Value::Null,
                "reconciledAt": reconciled_at,
            }));
        };
        for (field, val) in [
            ("transferId", transfer.as_str()),
            ("sourceFleetId", meta.source_fleet_id),
            ("destinationFleetId", meta.destination_fleet_id),
            ("policyId", policy.as_str()),
            ("backupId", meta.backup_id),
            ("objectSetDigest", meta.object_set_digest),
        ] {
            if existing.get(field).and_then(Value::as_str) != Some(val) {
                return Err(FederationNodeError::new(
                    "FEDERATION_TRANSFER_IDENTITY_CONFLICT",
                ));
            }
        }
        if transfer != expected_transfer {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_IDENTITY_CONFLICT",
            ));
        }
        let state = existing
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let record_digest = canonical_digest(
            &record_identity_projection(&existing),
            "FEDERATION_TRANSFER_CANONICAL_PAYLOAD_INVALID",
        )?;
        Ok(json!({
            "schema": TRANSFER_RECONCILIATION_SCHEMA,
            "transferId": transfer,
            "status": if state == STATE_SUCCEEDED { "SUCCEEDED" } else { "RESUME" },
            "state": state,
            "revision": existing.get("revision").cloned().unwrap_or(Value::Null),
            "role": existing.get("role").cloned().unwrap_or(Value::Null),
            "identityDigest": existing.get("identityDigest").cloned().unwrap_or(Value::Null),
            "recordDigest": record_digest,
            "reconciledAt": reconciled_at,
        }))
    }
}

pub fn state_index(state: &str) -> Option<usize> {
    TRANSFER_STATES.iter().position(|s| *s == state)
}

fn record_identity_projection(record: &Value) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(obj) = record.as_object() {
        for (k, v) in obj {
            if !matches!(k.as_str(), "updatedAt" | "revision" | "recordDigest") {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(map)
}

fn typed_sha256_bytes(bytes: &[u8]) -> String {
    super::typed_sha256_str(bytes)
}

fn transfer_identity_binding_digest(
    transfer_id: &str,
    source_fleet_id: &str,
    destination_fleet_id: &str,
    policy_id: &str,
    backup_id: &str,
    object_set_digest: &str,
    err_code: &'static str,
) -> Result<String, FederationNodeError> {
    let binding = json!({
        "schema": TRANSFER_IDENTITY_BINDING_SCHEMA,
        "transferId": transfer_id,
        "sourceFleetId": source_fleet_id,
        "destinationFleetId": destination_fleet_id,
        "policyId": policy_id,
        "backupId": backup_id,
        "objectSetDigest": object_set_digest,
    });
    canonical_digest(&binding, err_code)
}

fn build_state_payload(
    transfer_id: &str,
    state: &str,
    details: &Value,
) -> Result<(String, String), FederationNodeError> {
    let payload = json!({
        "schema": TRANSFER_STATE_PAYLOAD_SCHEMA,
        "transferId": transfer_id,
        "state": state,
        "details": details,
    });
    let payload_json = canonical_json(&payload, "FEDERATION_TRANSFER_CANONICAL_PAYLOAD_INVALID")?;
    let payload_digest = typed_sha256_bytes(payload_json.as_bytes());
    Ok((payload_json, payload_digest))
}

fn extract_verified_state_details(
    payload_json: &str,
    payload_digest: &str,
    expected_transfer_id: &str,
    expected_state: &str,
) -> Result<Value, FederationNodeError> {
    let payload: Value = serde_json::from_str(payload_json)
        .map_err(|_| FederationNodeError::new("FEDERATION_TRANSFER_COMMITMENT_INVALID"))?;
    let obj = payload
        .as_object()
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_COMMITMENT_INVALID"))?;
    if obj.len() != 4
        || obj.get("schema").and_then(Value::as_str) != Some(TRANSFER_STATE_PAYLOAD_SCHEMA)
        || obj.get("transferId").and_then(Value::as_str) != Some(expected_transfer_id)
        || obj.get("state").and_then(Value::as_str) != Some(expected_state)
    {
        return Err(FederationNodeError::new(
            "FEDERATION_TRANSFER_COMMITMENT_INVALID",
        ));
    }
    let details = obj
        .get("details")
        .filter(|value| value.is_object())
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_COMMITMENT_INVALID"))?;
    let expected_pdig = typed_sha256_bytes(
        canonical_json(&payload, "FEDERATION_TRANSFER_COMMITMENT_INVALID")?.as_bytes(),
    );
    if expected_pdig != payload_digest {
        return Err(FederationNodeError::new(
            "FEDERATION_TRANSFER_COMMITMENT_INVALID",
        ));
    }
    Ok(details.clone())
}

type TransferJournalRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
);

fn read_transfer_row(
    conn: &Connection,
    transfer_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<TransferJournalRow> = conn
        .query_row(
            "SELECT transfer_id, identity_digest, local_fleet_id, role,
                    source_fleet_id, destination_fleet_id, policy_id, backup_id,
                    object_set_digest, state, state_payload_digest, state_payload_json,
                    created_at, updated_at, revision
             FROM federation_transfers WHERE transfer_id = ?1",
            params![transfer_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRANSFER_JOURNAL_DB_ERROR", e.to_string())
        })?;
    let Some((
        tid,
        identity_digest,
        local_fleet_id,
        role,
        source_fleet_id,
        destination_fleet_id,
        policy_id,
        backup_id,
        object_set_digest,
        state,
        state_payload_digest,
        state_payload_json,
        created_at,
        updated_at,
        revision,
    )) = row
    else {
        return Ok(None);
    };
    let state_details =
        extract_verified_state_details(&state_payload_json, &state_payload_digest, &tid, &state)?;
    let expected_identity_digest = transfer_identity_binding_digest(
        &tid,
        &source_fleet_id,
        &destination_fleet_id,
        &policy_id,
        &backup_id,
        &object_set_digest,
        "FEDERATION_TRANSFER_COMMITMENT_INVALID",
    )?;
    if expected_identity_digest != identity_digest {
        return Err(FederationNodeError::new(
            "FEDERATION_TRANSFER_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": TRANSFER_JOURNAL_RECORD_SCHEMA,
        "transferId": tid,
        "identityDigest": identity_digest,
        "localFleetId": local_fleet_id,
        "role": role,
        "sourceFleetId": source_fleet_id,
        "destinationFleetId": destination_fleet_id,
        "policyId": policy_id,
        "backupId": backup_id,
        "objectSetDigest": object_set_digest,
        "state": state,
        "stateDetails": state_details,
        "statePayloadDigest": state_payload_digest,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "revision": revision,
    })))
}

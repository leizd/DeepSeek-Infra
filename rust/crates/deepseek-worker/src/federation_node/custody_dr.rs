//! Sender replica verification, federated durability ledger
//! (`federated_durability.sqlite3`), receiver custody capability registry
//! (`federation_custody_capability.sqlite3`), and recovery-capable DR drill
//! execution & attestation verification.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use deepseek_federation::attestation::{
    CurrentSignerAuthorization, MAX_REMOTE_COMMIT_BYTES, MAX_REMOTE_RECEIPT_BYTES,
    ReplicaAttestation, ReplicaTransferBinding, ReplicaVerificationContext, attestation_digest,
    derive_transfer_id, verify_replica_attestation, verify_replica_attestation_document,
    verify_replica_remote_documents,
};
use deepseek_federation::{
    OnlineFleetSigner, PURPOSE_DR_ATTESTATION, sign_federation_document, validate_fleet_identity,
    verify_federation_document,
};
use deepseek_gateway::backup_dr_drill_exec_routes::run_recovery_drill;
use deepseek_gateway::backup_remote_restore_routes::create_restore_from_target;
use deepseek_gateway::backup_restore_tx_routes::{
    read_remote_restore_session, release_session_holds,
};
use deepseek_gateway::backup_secret_slots::{clear_secret, put_secret_bytes};
use deepseek_gateway::backup_target_store::{
    commit_marker_rel_key, open_target_store, receipt_rel_key,
};
use deepseek_policy::backup_unlock::derive_recipients;
use deepseek_storage::receipt::ReceiptV4;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::journal::{
    FederatedTransferJournal, ROLE_SENDER, STATE_LOCAL_RECORDED, STATE_REMOTE_COMMITTED,
    STATE_REMOTE_VERIFYING, STATE_SUCCEEDED,
};
use super::receiver::{FederatedReplicaReceiver, normalize_failure_domain_metadata};
use super::trust::{
    MAX_ATTESTATION_FUTURE_SKEW_SECONDS, MAX_DR_ATTESTATION_BYTES, PeerTrustRegistry,
    validate_exact_keys, validate_peer_metadata,
};
use super::{
    FederationNodeError, app_error_to_domain, canonical_digest, canonical_json, encode_hex,
    format_utc_ts, now_utc_iso, open_sqlite, parse_utc_ts, positive_u64, require_object,
    typed_sha256_str, validate_audit_text, validate_control, validate_fleet,
    validate_signer_key_id, validate_typed_digest,
};

pub const COLD_CUSTODY: &str = "COLD_CUSTODY";
pub const RECOVERY_CAPABLE: &str = "RECOVERY_CAPABLE";
pub const CUSTODY_CAPABILITY_RECORD_SCHEMA: &str = "federation-custody-capability-v1";
pub const CUSTODY_CAPABILITY_EVENT_SCHEMA: &str = "federation-custody-capability-event-v1";
pub const CUSTODY_CAPABILITY_IDENTITY_SCHEMA: &str = "federation-custody-capability-identity-v1";

pub const FEDERATED_COPY_RECORD_SCHEMA: &str = "federated-copy-record-v1";
pub const FEDERATED_DURABILITY_STATUS_SCHEMA: &str = "federated-durability-status-v1";

pub const DR_DRILL_ATTESTATION_SCHEMA: &str = "federated-dr-drill-attestation-v1";
pub const PRODUCTION_RESTORE_PATH: &str = "backup-recovery-drill-production-v1";
pub const MAX_DR_ATTESTATION_LIFETIME_SECONDS: i64 = 300;
const DEFAULT_DR_ATTESTATION_LIFETIME_SECONDS: i64 = 300;
const MAX_SOURCE_REVISION_BYTES: usize = 512;

const CREATE_CUSTODY_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_custody_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    fleet_id TEXT NOT NULL,
    root_key_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_CAPABILITIES_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_custody_capabilities (
    peer_fleet_id TEXT PRIMARY KEY,
    peer_root_fingerprint TEXT NOT NULL,
    mode TEXT NOT NULL CHECK(mode IN ('COLD_CUSTODY', 'RECOVERY_CAPABLE')),
    credential_provider TEXT,
    credential_ref TEXT,
    age_recipient TEXT,
    age_recipient_digest TEXT,
    configured_by TEXT NOT NULL,
    configured_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    CHECK(
        (mode = 'COLD_CUSTODY' AND credential_provider IS NULL AND credential_ref IS NULL
         AND age_recipient IS NULL AND age_recipient_digest IS NULL)
        OR
        (mode = 'RECOVERY_CAPABLE' AND credential_provider IS NOT NULL AND credential_ref IS NOT NULL
         AND age_recipient IS NOT NULL AND age_recipient_digest IS NOT NULL)
    )
)";

const CREATE_CUSTODY_EVENTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_custody_capability_events (
    event_sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_fleet_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    previous_mode TEXT,
    next_mode TEXT NOT NULL,
    actor TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_custody_capabilities(peer_fleet_id)
)";

const CREATE_CUSTODY_EVENT_INDEX_SQL: &str = "
CREATE UNIQUE INDEX IF NOT EXISTS idx_federation_custody_event_revision
ON federation_custody_capability_events(peer_fleet_id, revision)";

const CREATE_DURABILITY_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federated_durability_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    local_fleet_id TEXT NOT NULL,
    root_key_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_COPIES_SQL: &str = "
CREATE TABLE IF NOT EXISTS federated_copies (
    transfer_id TEXT PRIMARY KEY,
    source_fleet_id TEXT NOT NULL,
    destination_fleet_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    backup_id TEXT NOT NULL,
    object_set_digest TEXT NOT NULL,
    remote_target_id TEXT NOT NULL,
    remote_receipt_digest TEXT NOT NULL,
    remote_commit_digest TEXT NOT NULL,
    attestation_digest TEXT NOT NULL,
    attestation_sequence INTEGER NOT NULL CHECK(attestation_sequence >= 1),
    signer_key_id TEXT NOT NULL,
    failure_domain TEXT NOT NULL,
    peer_metadata_json TEXT NOT NULL,
    committed_at TEXT NOT NULL,
    attestation_accepted_at TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    record_digest TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    status TEXT NOT NULL CHECK(status = 'FEDERATED_COMMITTED'),
    local_durability_credit INTEGER NOT NULL CHECK(local_durability_credit = 0),
    UNIQUE(destination_fleet_id, attestation_sequence)
)";

const CREATE_COPY_LOOKUP_INDEX_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_federated_copies_object
ON federated_copies(policy_id, backup_id, object_set_digest, destination_fleet_id)";

type VaultEntries = Arc<Mutex<HashMap<(String, String), Zeroizing<Vec<u8>>>>>;
type CustodyExistingRow = (String, Option<String>, Option<String>, Option<String>, i64);
type CustodyColdRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
type CustodyRecordRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    i64,
);
type CopyRecordRow = (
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
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    i64,
);

#[derive(Debug, Clone, Default)]
pub struct RecoveryIdentityVault {
    entries: VaultEntries,
}

impl RecoveryIdentityVault {
    pub fn store(&self, provider: &str, cred_ref: &str, secret: Zeroizing<Vec<u8>>) {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.insert((provider.to_string(), cred_ref.to_string()), secret);
    }

    pub fn get(&self, provider: &str, cred_ref: &str) -> Option<Zeroizing<Vec<u8>>> {
        let guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .get(&(provider.to_string(), cred_ref.to_string()))
            .cloned()
    }
}

#[derive(Debug, Clone)]
pub struct FederationCustodyCapabilityRegistry {
    db_path: PathBuf,
    local_identity: Value,
    vault: RecoveryIdentityVault,
}

impl FederationCustodyCapabilityRegistry {
    pub fn open(db_path: &Path, local_identity: Value) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&local_identity)?;
        let reg = Self {
            db_path: db_path.to_path_buf(),
            local_identity,
            vault: RecoveryIdentityVault::default(),
        };
        reg.ensure_schema()?;
        reg.bind_identity()?;
        Ok(reg)
    }

    fn connect(&self) -> Result<Connection, FederationNodeError> {
        open_sqlite(&self.db_path, "FEDERATION_CUSTODY_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_CUSTODY_IDENTITY_SQL};
             {CREATE_CAPABILITIES_SQL};
             {CREATE_CUSTODY_EVENTS_SQL};
             {CREATE_CUSTODY_EVENT_INDEX_SQL};"
        ))
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
        })
    }

    fn bind_identity(&self) -> Result<(), FederationNodeError> {
        let id_json = canonical_json(
            &self.local_identity,
            "FEDERATION_CUSTODY_CANONICAL_PAYLOAD_INVALID",
        )?;
        let id_dig = typed_sha256_str(id_json.as_bytes());
        let fleet_id = self
            .local_identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_key = self
            .local_identity
            .get("rootKeyId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_fp = self
            .local_identity
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bound_at = now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT fleet_id, root_key_id, root_fingerprint, identity_digest, identity_json
                 FROM federation_custody_identity WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_custody_identity (
                        singleton, fleet_id, root_key_id, root_fingerprint,
                        identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                    params![fleet_id, root_key, root_fp, id_dig, id_json, bound_at],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
                })?;
            }
            Some((f, rkid, rfp, dig, js)) => {
                if f != fleet_id
                    || rkid != root_key
                    || rfp != root_fp
                    || dig != id_dig
                    || js != id_json
                {
                    return Err(FederationNodeError::new(
                        "FEDERATION_CUSTODY_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn configure_peer_from_node(
        &self,
        peer_registry: &PeerTrustRegistry,
        local_fleet_id: &str,
        custody: &Value,
        recovery_identity: Option<&Zeroizing<Vec<u8>>>,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let obj = require_object(custody, "FEDERATION_NODE_CUSTODY_CONFIG_INVALID")?;
        let peer_fleet_id = validate_fleet(
            obj.get("peerFleetId"),
            "FEDERATION_CUSTODY_PEER_FLEET_ID_INVALID",
        )?;
        let mode = obj.get("mode").and_then(Value::as_str).unwrap_or_default();
        let actor = validate_audit_text(obj.get("actor"), "FEDERATION_CUSTODY_ACTOR_INVALID")?;
        let peer_rec = peer_registry.require_active_peer(&peer_fleet_id)?;
        let peer_fp = peer_rec
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let (provider_name, cred_ref, recipient, recipient_dig) = if mode == COLD_CUSTODY {
            validate_exact_keys(
                obj,
                &["peerFleetId", "mode", "actor"],
                "FEDERATION_NODE_CUSTODY_CONFIG_INVALID",
            )?;
            if recovery_identity.is_some() {
                return Err(FederationNodeError::new(
                    "FEDERATION_NODE_CUSTODY_CONFIG_INVALID",
                ));
            }
            (None, None, None, None)
        } else if mode == RECOVERY_CAPABLE {
            validate_exact_keys(
                obj,
                &["peerFleetId", "mode", "actor", "ageRecipient"],
                "FEDERATION_RECOVERY_IDENTITY_BINDING_REQUIRED",
            )?;
            let Some(secret_bytes) = recovery_identity.filter(|s| !s.is_empty()) else {
                return Err(FederationNodeError::new(
                    "FEDERATION_RECOVERY_IDENTITY_BINDING_REQUIRED",
                ));
            };
            let recipient = validate_age_recipient(obj.get("ageRecipient"))?;
            let secret_str = std::str::from_utf8(secret_bytes)
                .map_err(|_| FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_INVALID"))?;
            let derived = derive_recipients(secret_str)
                .map_err(|_| FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_INVALID"))?;
            if !derived.iter().any(|r| r == &recipient) {
                return Err(FederationNodeError::new(
                    "FEDERATION_RECOVERY_IDENTITY_RECIPIENT_MISMATCH",
                ));
            }
            let hash = encode_hex(&Sha256::digest(
                format!("{local_fleet_id}:{peer_fleet_id}:{recipient}").as_bytes(),
            ));
            let pname = format!("federation-node-{}", &hash[..20]);
            let cref = "preprovisioned-age-identity".to_string();
            self.vault.store(&pname, &cref, secret_bytes.clone());
            let rdig = typed_sha256_str(recipient.as_bytes());
            (Some(pname), Some(cref), Some(recipient), Some(rdig))
        } else {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_CUSTODY_CONFIG_INVALID",
            ));
        };

        let timestamp = format_utc_ts(now_ts, "FEDERATION_CUSTODY_TIMESTAMP_INVALID")?;
        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
            })?;
        let existing: Option<CustodyExistingRow> = tx
            .query_row(
                "SELECT mode, credential_provider, credential_ref, age_recipient, revision
                 FROM federation_custody_capabilities WHERE peer_fleet_id = ?1",
                params![peer_fleet_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
            })?;

        let (prev_mode, next_rev, event_type) = match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_custody_capabilities (
                        peer_fleet_id, peer_root_fingerprint, mode,
                        credential_provider, credential_ref, age_recipient, age_recipient_digest,
                        configured_by, configured_at, updated_at, revision
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, 1)",
                    params![
                        peer_fleet_id,
                        peer_fp,
                        mode,
                        provider_name,
                        cred_ref,
                        recipient,
                        recipient_dig,
                        actor,
                        timestamp,
                    ],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
                })?;
                (None, 1_i64, "CUSTODY_CAPABILITY_CONFIGURED")
            }
            Some((ex_mode, ex_prov, ex_ref, ex_rec, rev)) => {
                if ex_mode == mode
                    && ex_prov == provider_name
                    && ex_ref == cred_ref
                    && ex_rec == recipient
                {
                    return read_custody_record(&tx, &peer_fleet_id)?.ok_or_else(|| {
                        FederationNodeError::new("FEDERATION_CUSTODY_NOT_CONFIGURED")
                    });
                }
                let nr = rev + 1;
                tx.execute(
                    "UPDATE federation_custody_capabilities
                     SET peer_root_fingerprint = ?1, mode = ?2,
                         credential_provider = ?3, credential_ref = ?4,
                         age_recipient = ?5, age_recipient_digest = ?6,
                         configured_by = ?7, updated_at = ?8, revision = ?9
                     WHERE peer_fleet_id = ?10 AND revision = ?11",
                    params![
                        peer_fp,
                        mode,
                        provider_name,
                        cred_ref,
                        recipient,
                        recipient_dig,
                        actor,
                        timestamp,
                        nr,
                        peer_fleet_id,
                        rev,
                    ],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
                })?;
                (Some(ex_mode), nr, "CUSTODY_CAPABILITY_UPDATED")
            }
        };

        tx.execute(
            "INSERT INTO federation_custody_capability_events (
                peer_fleet_id, event_type, previous_mode, next_mode, actor, occurred_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                peer_fleet_id,
                event_type,
                prev_mode,
                mode,
                actor,
                timestamp,
                next_rev,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
        })?;
        let record = read_custody_record(&tx, &peer_fleet_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CUSTODY_NOT_CONFIGURED"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn open_recovery_identity(
        &self,
        peer_registry: &PeerTrustRegistry,
        source_fleet_id: &str,
    ) -> Result<Zeroizing<Vec<u8>>, FederationNodeError> {
        let peer_rec = peer_registry.require_active_peer(source_fleet_id)?;
        let peer_fp = peer_rec
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let conn = self.connect()?;
        let row: Option<CustodyColdRow> = conn
            .query_row(
                "SELECT peer_root_fingerprint, mode, credential_provider, credential_ref, age_recipient
                 FROM federation_custody_capabilities WHERE peer_fleet_id = ?1",
                params![source_fleet_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
            })?;
        let Some((row_fp, mode, Some(prov), Some(cref), Some(rec))) = row else {
            return Err(FederationNodeError::new(
                "FEDERATION_DR_COLD_CUSTODY_FORBIDDEN",
            ));
        };
        if row_fp != peer_fp {
            return Err(FederationNodeError::new(
                "FEDERATION_CUSTODY_PEER_FINGERPRINT_MISMATCH",
            ));
        }
        if mode != RECOVERY_CAPABLE {
            return Err(FederationNodeError::new(
                "FEDERATION_DR_COLD_CUSTODY_FORBIDDEN",
            ));
        }
        let secret = self
            .vault
            .get(&prov, &cref)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_NOT_PREPROVISIONED")
            })?;
        let secret_str = std::str::from_utf8(&secret)
            .map_err(|_| FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_INVALID"))?;
        let derived = derive_recipients(secret_str)
            .map_err(|_| FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_INVALID"))?;
        if !derived.iter().any(|r| r == &rec) {
            return Err(FederationNodeError::new(
                "FEDERATION_RECOVERY_IDENTITY_RECIPIENT_MISMATCH",
            ));
        }
        Ok(secret)
    }
}

#[derive(Debug, Clone)]
pub struct FederatedDurabilityLedger {
    db_path: PathBuf,
    local_identity: Value,
}

impl FederatedDurabilityLedger {
    pub fn open(db_path: &Path, local_identity: Value) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&local_identity)?;
        let ledger = Self {
            db_path: db_path.to_path_buf(),
            local_identity,
        };
        ledger.ensure_schema()?;
        ledger.bind_local_identity()?;
        Ok(ledger)
    }

    pub fn local_fleet_id(&self) -> &str {
        self.local_identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn connect(&self) -> Result<Connection, FederationNodeError> {
        open_sqlite(&self.db_path, "FEDERATED_DURABILITY_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_DURABILITY_IDENTITY_SQL};
             {CREATE_COPIES_SQL};
             {CREATE_COPY_LOOKUP_INDEX_SQL};"
        ))
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
        })
    }

    fn bind_local_identity(&self) -> Result<(), FederationNodeError> {
        let id_json = canonical_json(
            &self.local_identity,
            "FEDERATED_DURABILITY_CANONICAL_PAYLOAD_INVALID",
        )?;
        let id_dig = typed_sha256_str(id_json.as_bytes());
        let fleet_id = self.local_fleet_id().to_string();
        let root_key = self
            .local_identity
            .get("rootKeyId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_fp = self
            .local_identity
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bound_at = now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT local_fleet_id, root_key_id, root_fingerprint, identity_digest, identity_json
                 FROM federated_durability_identity WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federated_durability_identity (
                        singleton, local_fleet_id, root_key_id, root_fingerprint,
                        identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                    params![fleet_id, root_key, root_fp, id_dig, id_json, bound_at],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATED_DURABILITY_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATED_DURABILITY_DB_ERROR",
                        e.to_string(),
                    )
                })?;
            }
            Some((f, rkid, rfp, dig, js)) => {
                if f != fleet_id
                    || rkid != root_key
                    || rfp != root_fp
                    || dig != id_dig
                    || js != id_json
                {
                    return Err(FederationNodeError::new(
                        "FEDERATED_DURABILITY_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn record_verified_copy(
        &self,
        peer_registry: &PeerTrustRegistry,
        sender_journal: &FederatedTransferJournal,
        transfer_id: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATED_DURABILITY_TRANSFER_ID_INVALID",
        )?;
        let transfer = sender_journal
            .get_transfer(&tid)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        if transfer.get("role").and_then(Value::as_str) != Some(ROLE_SENDER)
            || transfer.get("localFleetId").and_then(Value::as_str) != Some(self.local_fleet_id())
            || transfer.get("sourceFleetId").and_then(Value::as_str) != Some(self.local_fleet_id())
        {
            return Err(FederationNodeError::new(
                "FEDERATED_DURABILITY_SOURCE_FLEET_MISMATCH",
            ));
        }
        let destination = validate_fleet(
            transfer.get("destinationFleetId"),
            "FEDERATED_DURABILITY_FLEET_ID_INVALID",
        )?;
        let peer_rec = peer_registry.require_active_peer(&destination)?;
        let peer_meta =
            validate_peer_metadata(peer_rec.get("pinnedMetadata").unwrap_or(&Value::Null))?;
        let att_rec = peer_registry
            .get_replica_attestation(&destination, &tid)?
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_NOT_ACCEPTED")
            })?;
        let att = att_rec
            .get("attestation")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_INVALID"))?;

        let state = transfer
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if state != STATE_REMOTE_COMMITTED
            && state != STATE_LOCAL_RECORDED
            && state != STATE_SUCCEEDED
        {
            return Err(FederationNodeError::new(
                "FEDERATION_TRANSFER_TRANSITION_INVALID",
            ));
        }

        let policy_id = transfer
            .get("policyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let backup_id = transfer
            .get("backupId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let obj_digest = transfer
            .get("objectSetDigest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let remote_target_id = att
            .get("remoteTargetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let remote_receipt_digest = att
            .get("remoteReceiptDigest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let remote_commit_digest = att
            .get("remoteCommitDigest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let att_digest = att_rec
            .get("attestationDigest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let att_seq = att_rec.get("sequence").and_then(Value::as_i64).unwrap_or(0);
        let skey = att_rec
            .get("signerKeyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fdomain = att
            .get("failureDomain")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let committed_at = att
            .get("committedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let acc_at = att_rec
            .get("acceptedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let peer_meta_json =
            canonical_json(&peer_meta, "FEDERATED_DURABILITY_CANONICAL_PAYLOAD_INVALID")?;
        let recorded_at = format_utc_ts(now_ts, "FEDERATED_DURABILITY_TIMESTAMP_INVALID")?;

        let identity_body = json!({
            "schema": FEDERATED_COPY_RECORD_SCHEMA,
            "transferId": tid,
            "sourceFleetId": self.local_fleet_id(),
            "destinationFleetId": destination,
            "policyId": policy_id,
            "backupId": backup_id,
            "objectSetDigest": obj_digest,
            "remoteTargetId": remote_target_id,
            "remoteReceiptDigest": remote_receipt_digest,
            "remoteCommitDigest": remote_commit_digest,
            "attestationDigest": att_digest,
            "attestationSequence": att_seq,
            "signerKeyId": skey,
            "failureDomain": fdomain,
            "peerMetadata": peer_meta,
            "committedAt": committed_at,
            "attestationAcceptedAt": acc_at,
            "status": "FEDERATED_COMMITTED",
            "localDurabilityCredit": false,
        });
        let record_digest = canonical_digest(
            &identity_body,
            "FEDERATED_DURABILITY_CANONICAL_PAYLOAD_INVALID",
        )?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT record_digest, destination_fleet_id FROM federated_copies WHERE transfer_id = ?1",
                params![tid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
            })?;
        if let Some((ex_rdig, _)) = existing {
            if ex_rdig != record_digest {
                return Err(FederationNodeError::new(
                    "FEDERATED_DURABILITY_IDENTITY_CONFLICT",
                ));
            }
        } else {
            tx.execute(
                "INSERT INTO federated_copies (
                    transfer_id, source_fleet_id, destination_fleet_id,
                    policy_id, backup_id, object_set_digest,
                    remote_target_id, remote_receipt_digest, remote_commit_digest,
                    attestation_digest, attestation_sequence, signer_key_id,
                    failure_domain, peer_metadata_json, committed_at, attestation_accepted_at,
                    recorded_at, record_digest, revision, status, local_durability_credit
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 1, 'FEDERATED_COMMITTED', 0)",
                params![
                    tid,
                    self.local_fleet_id(),
                    destination,
                    policy_id,
                    backup_id,
                    obj_digest,
                    remote_target_id,
                    remote_receipt_digest,
                    remote_commit_digest,
                    att_digest,
                    att_seq,
                    skey,
                    fdomain,
                    peer_meta_json,
                    committed_at,
                    acc_at,
                    recorded_at,
                    record_digest,
                ],
            )
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
            })?;
        }
        let rec = read_copy_record(&tx, &tid)?
            .ok_or_else(|| FederationNodeError::new("FEDERATED_DURABILITY_RECORD_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
        })?;

        let mut cur_transfer = transfer;
        if cur_transfer.get("state").and_then(Value::as_str) == Some(STATE_REMOTE_COMMITTED) {
            let rev = cur_transfer
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            cur_transfer = sender_journal.advance_transfer(
                &tid,
                rev,
                STATE_LOCAL_RECORDED,
                &json!({
                    "attestationDigest": att_digest,
                    "recordDigest": record_digest,
                }),
                now_ts,
            )?;
        }
        if cur_transfer.get("state").and_then(Value::as_str) == Some(STATE_LOCAL_RECORDED) {
            let rev = cur_transfer
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let _ = sender_journal.advance_transfer(
                &tid,
                rev,
                STATE_SUCCEEDED,
                &json!({
                    "remoteTargetId": remote_target_id,
                    "failureDomain": fdomain,
                    "attestationSequence": att_seq,
                }),
                now_ts,
            )?;
        }
        Ok(rec)
    }
}

pub fn verify_and_record_replica_attestation(
    attestation: &Value,
    peer_registry: &PeerTrustRegistry,
    sender_journal: &FederatedTransferJournal,
    source_receipt: &Value,
    remote_receipt_bytes: &[u8],
    remote_commit_bytes: &[u8],
    now_ts: i64,
) -> Result<Value, FederationNodeError> {
    let att_json = canonical_json(attestation, "FEDERATION_REPLICA_ATTESTATION_INVALID")?;
    let aobj = require_object(attestation, "FEDERATION_REPLICA_ATTESTATION_INVALID")?;
    let tid = validate_typed_digest(
        aobj.get("transferId"),
        "FEDERATION_REPLICA_ATTESTATION_TRANSFER_ID_INVALID",
    )?;
    let transfer = sender_journal
        .get_transfer(&tid)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
    let local_fleet = peer_registry.local_fleet_id();
    if transfer.get("role").and_then(Value::as_str) != Some(ROLE_SENDER)
        || transfer.get("sourceFleetId").and_then(Value::as_str) != Some(local_fleet)
        || transfer.get("localFleetId").and_then(Value::as_str) != Some(local_fleet)
    {
        return Err(FederationNodeError::new(
            "FEDERATION_TRANSFER_ROLE_MISMATCH",
        ));
    }
    let destination = validate_fleet(
        transfer.get("destinationFleetId"),
        "FEDERATION_REPLICA_ATTESTATION_FLEET_ID_INVALID",
    )?;
    let peer_rec = peer_registry.require_active_peer(&destination)?;
    let root_identity = peer_rec
        .get("identity")
        .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
    let pinned_meta =
        normalize_failure_domain_metadata(peer_rec.get("pinnedMetadata").unwrap_or(&Value::Null))?;
    let skey = validate_signer_key_id(aobj.get("signerKeyId"), "FEDERATION_SIGNER_KEY_ID_INVALID")?;
    let signer_rec = peer_registry.require_active_signer(
        &destination,
        &skey,
        now_ts,
        deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
    )?;
    let signer_auth = CurrentSignerAuthorization {
        active: signer_rec
            .get("active")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        certificate_digest: signer_rec
            .get("certificateDigest")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        signer_key_id: skey,
    };
    let mut src_obj = source_receipt
        .as_object()
        .cloned()
        .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_SOURCE_RECEIPT_V4_INVALID"))?;
    src_obj.entry("pinned").or_insert(Value::Bool(false));
    src_obj.entry("lineageId").or_insert(Value::Null);
    src_obj.entry("parentBackupId").or_insert(Value::Null);
    src_obj.entry("baseBackupId").or_insert(Value::Null);
    src_obj.entry("chunkProtocol").or_insert(Value::Null);
    let source_r: ReceiptV4 = serde_json::from_value(Value::Object(src_obj))
        .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_SOURCE_RECEIPT_V4_INVALID"))?;
    let binding = ReplicaTransferBinding {
        backup_id: transfer
            .get("backupId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        destination_fleet_id: destination.clone(),
        object_set_digest: transfer
            .get("objectSetDigest")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        policy_id: transfer
            .get("policyId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        source_fleet_id: local_fleet.to_string(),
        transfer_id: tid.clone(),
    };
    let now_iso = format_utc_ts(now_ts, "FEDERATION_REPLICA_ATTESTATION_TIMESTAMP_INVALID")?;
    let ctx = ReplicaVerificationContext {
        root_identity,
        signer_authorization: &signer_auth,
        pinned_metadata: &pinned_meta,
        transfer: &binding,
        source_receipt: &source_r,
        remote_receipt_bytes,
        remote_commit_bytes,
        now: &now_iso,
        max_future_skew_seconds: MAX_ATTESTATION_FUTURE_SKEW_SECONDS as u64,
    };
    let parsed_att = verify_replica_attestation_document(att_json.as_bytes(), &ctx)?;
    let accepted = peer_registry.record_replica_attestation(
        &destination,
        &tid,
        parsed_att.sequence,
        attestation,
        now_ts,
    )?;

    let state = transfer
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if state == STATE_REMOTE_VERIFYING {
        let rev = transfer
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        sender_journal.advance_transfer(
            &tid,
            rev,
            STATE_REMOTE_COMMITTED,
            &json!({
                "targetId": parsed_att.remote_target_id,
                "backupId": parsed_att.backup_id,
                "objectSetDigest": parsed_att.object_set_digest,
                "remoteReceiptDigest": parsed_att.remote_receipt_digest,
                "remoteCommitDigest": parsed_att.remote_commit_digest,
            }),
            now_ts,
        )?;
    }
    Ok(accepted)
}

pub struct FederatedDrDrillContext<'a> {
    pub replica_attestation: &'a Value,
    pub transfer_id: &'a str,
    pub remote_target_id: &'a str,
    pub sequence: u64,
    pub workspace_root: &'a Path,
}

pub fn run_federated_dr_drill(
    signer: &OnlineFleetSigner,
    receiver: &FederatedReplicaReceiver,
    peer_registry: &PeerTrustRegistry,
    custody_registry: &FederationCustodyCapabilityRegistry,
    ctx: &FederatedDrDrillContext<'_>,
) -> Result<(Value, Value), FederationNodeError> {
    if ctx.sequence < 1 {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_ATTESTATION_SEQUENCE_INVALID",
        ));
    }
    let tid = validate_typed_digest(
        Some(&Value::String(ctx.transfer_id.to_string())),
        "FEDERATED_DR_TRANSFER_ID_INVALID",
    )?;
    let rtarget = validate_control(
        Some(&Value::String(ctx.remote_target_id.to_string())),
        "FEDERATED_DR_REMOTE_TARGET_INVALID",
    )?;

    let transfer = receiver
        .transfer_journal()
        .get_transfer(&tid)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
    let local_identity = receiver.transfer_journal().local_identity();
    if canonical_json(
        peer_registry.local_identity(),
        "FEDERATED_DR_LOCAL_IDENTITY_MISMATCH",
    )? != canonical_json(local_identity, "FEDERATED_DR_LOCAL_IDENTITY_MISMATCH")?
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_LOCAL_IDENTITY_MISMATCH",
        ));
    }
    let verified_replica: ReplicaAttestation =
        serde_json::from_value(ctx.replica_attestation.clone())
            .map_err(|_| FederationNodeError::new("FEDERATED_DR_REPLICA_ATTESTATION_INVALID"))?;
    let rep_signed_iso = verified_replica.signed_at.clone();
    let rep_cert = verified_replica.signer_certificate.clone();
    let _ = verify_federation_document(
        ctx.replica_attestation,
        &rep_cert,
        local_identity,
        deepseek_federation::attestation::REPLICA_ATTESTATION_SCHEMA,
        &rep_signed_iso,
        deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
    )?;

    let source_fleet = validate_fleet(
        Some(&Value::String(verified_replica.source_fleet_id.clone())),
        "FEDERATED_DR_FLEET_ID_INVALID",
    )?;
    let dest_fleet = validate_fleet(
        Some(&Value::String(
            verified_replica.destination_fleet_id.clone(),
        )),
        "FEDERATED_DR_FLEET_ID_INVALID",
    )?;
    if dest_fleet != receiver.transfer_journal().local_fleet_id()
        || verified_replica.transfer_id != tid
        || verified_replica.remote_target_id != rtarget
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REPLICA_ATTESTATION_BINDING_INVALID",
        ));
    }
    let backup_id = validate_control(transfer.get("backupId"), "FEDERATED_DR_BACKUP_ID_INVALID")?;

    // Ensure durable receipt/commit docs exist on target and bind the replica attestation.
    let store = open_target_store(&rtarget, false)
        .map_err(|e| app_error_to_domain(&e, "FEDERATED_DR_REMOTE_DOCUMENT_UNAVAILABLE"))?;
    if store.kind() != "s3" {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_PROVIDER_TARGET_REQUIRED",
        ));
    }
    let rkey = receipt_rel_key(&backup_id);
    let slot = format!("federation/replica/{tid}");
    let ckey = commit_marker_rel_key(
        transfer
            .get("policyId")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        &slot,
    );
    let rbytes = store
        .get_bytes(&rkey, 0, None)
        .map_err(|e| app_error_to_domain(&e, "FEDERATED_DR_REMOTE_DOCUMENT_UNAVAILABLE"))?
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_REMOTE_DOCUMENT_MISSING"))?;
    let cbytes = store
        .get_bytes(&ckey, 0, None)
        .map_err(|e| app_error_to_domain(&e, "FEDERATED_DR_REMOTE_DOCUMENT_UNAVAILABLE"))?
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_REMOTE_DOCUMENT_MISSING"))?;
    if rbytes.len() > MAX_REMOTE_RECEIPT_BYTES || cbytes.len() > MAX_REMOTE_COMMIT_BYTES {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REMOTE_DOCUMENT_TOO_LARGE",
        ));
    }
    if typed_sha256_str(&rbytes) != verified_replica.remote_receipt_digest {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_ATTESTATION_REMOTE_RECEIPT_DIGEST_MISMATCH",
        ));
    }
    if typed_sha256_str(&cbytes) != verified_replica.remote_commit_digest {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_ATTESTATION_REMOTE_COMMIT_DIGEST_MISMATCH",
        ));
    }

    let secret = custody_registry.open_recovery_identity(peer_registry, &source_fleet)?;

    struct RestoreCleanupGuard<'a> {
        root: &'a Path,
        restore_id: Option<String>,
    }
    impl Drop for RestoreCleanupGuard<'_> {
        fn drop(&mut self) {
            if let Some(ref rid) = self.restore_id {
                clear_secret(rid);
                if let Ok(Some(session)) = read_remote_restore_session(self.root, rid) {
                    release_session_holds(self.root, &session);
                }
            }
        }
    }

    let mut cleanup = RestoreCleanupGuard {
        root: ctx.workspace_root,
        restore_id: None,
    };
    let created = create_restore_from_target(ctx.workspace_root, &rtarget, &backup_id, None, None)
        .map_err(|_| FederationNodeError::new("FEDERATED_DR_PRODUCTION_RESTORE_FAILED"))?;
    let restore_id = created
        .get("restoreId")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("restore_") && s.len() <= 72)
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_PRODUCTION_RESTORE_FAILED"))?
        .to_string();
    cleanup.restore_id = Some(restore_id.clone());

    put_secret_bytes(&restore_id, "age-identity", &secret)
        .map_err(|_| FederationNodeError::new("FEDERATED_DR_PRODUCTION_RESTORE_FAILED"))?;
    drop(secret);

    let prod_result = run_recovery_drill(ctx.workspace_root, &restore_id)
        .map_err(|_| FederationNodeError::new("FEDERATED_DR_PRODUCTION_RESTORE_FAILED"))?;
    drop(cleanup);

    let _ = peer_registry.require_active_peer(&source_fleet)?;
    let now_ts = super::now_utc_ts();
    let expires_ts = now_ts + DEFAULT_DR_ATTESTATION_LIFETIME_SECONDS;
    let cert =
        peer_registry.require_local_signer(signer, now_ts, expires_ts, PURPOSE_DR_ATTESTATION)?;

    if prod_result.get("result").and_then(Value::as_str) != Some("success")
        || prod_result.get("restoreId").and_then(Value::as_str) != Some(restore_id.as_str())
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_PRODUCTION_RESTORE_FAILED",
        ));
    }
    if prod_result.get("cleanupCompleted").and_then(Value::as_bool) != Some(true) {
        return Err(FederationNodeError::new("FEDERATED_DR_CLEANUP_INCOMPLETE"));
    }
    let workspace_digest = validate_typed_digest(
        prod_result.get("workspaceDigest"),
        "FEDERATED_DR_WORKSPACE_DIGEST_INVALID",
    )?;
    let source_revision = prod_result
        .get("sourceRevision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= MAX_SOURCE_REVISION_BYTES)
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_SOURCE_REVISION_INVALID"))?
        .to_string();
    let started_ts = parse_utc_ts(
        prod_result.get("startedAt"),
        "FEDERATED_DR_TIMESTAMP_INVALID",
    )?;
    let completed_ts = parse_utc_ts(
        prod_result.get("completedAt"),
        "FEDERATED_DR_TIMESTAMP_INVALID",
    )?;
    let committed_ts = parse_utc_ts(
        Some(&Value::String(verified_replica.committed_at.clone())),
        "FEDERATED_DR_TIMESTAMP_INVALID",
    )?;
    let rto_ms = prod_result
        .get("durationMs")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0)
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_RTO_INVALID"))?;
    let signed_ts = now_ts.max(completed_ts);
    let adjusted_expires = signed_ts + DEFAULT_DR_ATTESTATION_LIFETIME_SECONDS;
    if started_ts < committed_ts || completed_ts < started_ts || completed_ts > signed_ts {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_TIME_BINDING_INVALID",
        ));
    }
    let rep_att_digest = attestation_digest(&verified_replica)?;
    let payload = json!({
        "schema": DR_DRILL_ATTESTATION_SCHEMA,
        "fleetId": signer.fleet_id(),
        "transferId": tid,
        "sourceFleetId": source_fleet,
        "destinationFleetId": dest_fleet,
        "backupId": backup_id,
        "objectSetDigest": verified_replica.object_set_digest,
        "remoteTargetId": rtarget,
        "remoteReceiptDigest": verified_replica.remote_receipt_digest,
        "remoteCommitDigest": verified_replica.remote_commit_digest,
        "replicaAttestationDigest": rep_att_digest,
        "restoreId": restore_id,
        "restorePath": PRODUCTION_RESTORE_PATH,
        "workspaceDigest": workspace_digest,
        "sourceRevision": source_revision,
        "startedAt": format_utc_ts(started_ts, "FEDERATED_DR_TIMESTAMP_INVALID")?,
        "completedAt": format_utc_ts(completed_ts, "FEDERATED_DR_TIMESTAMP_INVALID")?,
        "rtoMs": rto_ms,
        "cleanupCompleted": true,
        "sequence": ctx.sequence,
        "signerCertificate": Value::Object(cert),
        "signedAt": format_utc_ts(signed_ts, "FEDERATED_DR_TIMESTAMP_INVALID")?,
        "expiresAt": format_utc_ts(adjusted_expires, "FEDERATED_DR_TIMESTAMP_INVALID")?,
    });
    let signed = sign_federation_document(signer, &payload, Some(PURPOSE_DR_ATTESTATION))?;
    Ok((signed, prod_result))
}

pub fn verify_and_record_dr_drill_attestation(
    attestation: &Value,
    peer_registry: &PeerTrustRegistry,
    sender_journal: &FederatedTransferJournal,
    now_ts: i64,
) -> Result<Value, FederationNodeError> {
    let ajson = canonical_json(attestation, "FEDERATED_DR_ATTESTATION_INVALID")?;
    if ajson.len() > MAX_DR_ATTESTATION_BYTES {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_ATTESTATION_TOO_LARGE",
        ));
    }
    let aobj = require_object(attestation, "FEDERATED_DR_ATTESTATION_INVALID")?;
    validate_exact_keys(
        aobj,
        &[
            "schema",
            "fleetId",
            "transferId",
            "sourceFleetId",
            "destinationFleetId",
            "backupId",
            "objectSetDigest",
            "remoteTargetId",
            "remoteReceiptDigest",
            "remoteCommitDigest",
            "replicaAttestationDigest",
            "restoreId",
            "restorePath",
            "workspaceDigest",
            "sourceRevision",
            "startedAt",
            "completedAt",
            "rtoMs",
            "cleanupCompleted",
            "sequence",
            "signerCertificate",
            "signedAt",
            "expiresAt",
            "signerKeyId",
            "signatureAlgorithm",
            "signature",
        ],
        "FEDERATED_DR_ATTESTATION_FIELDS_INVALID",
    )?;
    let tid = validate_typed_digest(aobj.get("transferId"), "FEDERATED_DR_TRANSFER_ID_INVALID")?;
    let transfer = sender_journal
        .get_transfer(&tid)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
    let local_fleet = peer_registry.local_fleet_id();
    if transfer.get("role").and_then(Value::as_str) != Some(ROLE_SENDER)
        || transfer.get("localFleetId").and_then(Value::as_str) != Some(local_fleet)
        || transfer.get("sourceFleetId").and_then(Value::as_str) != Some(local_fleet)
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_SENDER_IDENTITY_MISMATCH",
        ));
    }
    let state = transfer
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if state != STATE_REMOTE_COMMITTED && state != STATE_LOCAL_RECORDED && state != STATE_SUCCEEDED
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REPLICA_NOT_COMMITTED",
        ));
    }
    let dest = validate_fleet(
        transfer.get("destinationFleetId"),
        "FEDERATED_DR_DESTINATION_FLEET_MISMATCH",
    )?;
    if aobj.get("sourceFleetId").and_then(Value::as_str) != Some(local_fleet) {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_SOURCE_FLEET_MISMATCH",
        ));
    }
    if aobj.get("destinationFleetId").and_then(Value::as_str) != Some(dest.as_str())
        || aobj.get("fleetId").and_then(Value::as_str) != Some(dest.as_str())
    {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_DESTINATION_FLEET_MISMATCH",
        ));
    }
    let backup_id = validate_control(aobj.get("backupId"), "FEDERATED_DR_BACKUP_ID_INVALID")?;
    if Some(backup_id.as_str()) != transfer.get("backupId").and_then(Value::as_str) {
        return Err(FederationNodeError::new("FEDERATED_DR_BACKUP_ID_MISMATCH"));
    }
    let obj_dig = validate_typed_digest(
        aobj.get("objectSetDigest"),
        "FEDERATED_DR_OBJECT_SET_DIGEST_INVALID",
    )?;
    if Some(obj_dig.as_str()) != transfer.get("objectSetDigest").and_then(Value::as_str) {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_OBJECT_SET_DIGEST_MISMATCH",
        ));
    }
    let expected_tid = derive_transfer_id(local_fleet, &dest, &backup_id, &obj_dig)?;
    if tid != expected_tid {
        return Err(FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"));
    }

    let rep_rec = peer_registry
        .get_replica_attestation(&dest, &tid)?
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_REPLICA_ATTESTATION_NOT_ACCEPTED"))?;
    let rep_att = rep_rec.get("attestation").ok_or_else(|| {
        FederationNodeError::new("FEDERATED_DR_REPLICA_ATTESTATION_RECORD_INVALID")
    })?;
    let rep_adig = rep_rec
        .get("attestationDigest")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if aobj.get("remoteTargetId") != rep_att.get("remoteTargetId") {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REMOTE_TARGET_MISMATCH",
        ));
    }
    if aobj.get("remoteReceiptDigest") != rep_att.get("remoteReceiptDigest") {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REMOTE_RECEIPT_MISMATCH",
        ));
    }
    if aobj.get("remoteCommitDigest") != rep_att.get("remoteCommitDigest") {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REMOTE_COMMIT_MISMATCH",
        ));
    }
    if aobj.get("replicaAttestationDigest").and_then(Value::as_str) != Some(rep_adig) {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_REPLICA_ATTESTATION_MISMATCH",
        ));
    }
    let restore_id = aobj
        .get("restoreId")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("restore_") && s.len() <= 72)
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_RESTORE_ID_INVALID"))?;
    if aobj.get("restorePath").and_then(Value::as_str) != Some(PRODUCTION_RESTORE_PATH) {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_RESTORE_PATH_INVALID",
        ));
    }
    let _ = validate_typed_digest(
        aobj.get("workspaceDigest"),
        "FEDERATED_DR_WORKSPACE_DIGEST_INVALID",
    )?;
    if aobj.get("cleanupCompleted").and_then(Value::as_bool) != Some(true) {
        return Err(FederationNodeError::new("FEDERATED_DR_CLEANUP_INCOMPLETE"));
    }
    let seq = positive_u64(
        aobj.get("sequence"),
        "FEDERATED_DR_ATTESTATION_SEQUENCE_INVALID",
    )?;
    let signed_ts = parse_utc_ts(
        aobj.get("signedAt"),
        "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    let expires_ts = parse_utc_ts(
        aobj.get("expiresAt"),
        "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    let started_ts = parse_utc_ts(
        aobj.get("startedAt"),
        "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    let completed_ts = parse_utc_ts(
        aobj.get("completedAt"),
        "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    let committed_ts = parse_utc_ts(
        rep_att.get("committedAt"),
        "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    if expires_ts <= signed_ts || expires_ts - signed_ts > MAX_DR_ATTESTATION_LIFETIME_SECONDS {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_ATTESTATION_LIFETIME_INVALID",
        ));
    }
    if now_ts >= expires_ts {
        return Err(FederationNodeError::new("FEDERATED_DR_ATTESTATION_EXPIRED"));
    }
    if signed_ts - now_ts > MAX_ATTESTATION_FUTURE_SKEW_SECONDS {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_ATTESTATION_FROM_FUTURE",
        ));
    }
    if started_ts < committed_ts || completed_ts < started_ts || completed_ts > signed_ts {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_TIME_BINDING_INVALID",
        ));
    }
    let rto_ms = aobj
        .get("rtoMs")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0)
        .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_RTO_INVALID"))?;
    let elapsed_ms = (completed_ts - started_ts).saturating_mul(1_000);
    if (rto_ms - elapsed_ms).abs() > 1_000 {
        return Err(FederationNodeError::new("FEDERATED_DR_RTO_TIME_MISMATCH"));
    }

    let peer_rec = peer_registry.require_active_peer(&dest)?;
    let peer_identity = peer_rec
        .get("identity")
        .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
    let skey = validate_signer_key_id(aobj.get("signerKeyId"), "FEDERATED_DR_SIGNER_INVALID")?;
    let _ = peer_registry.require_active_signer(&dest, &skey, now_ts, PURPOSE_DR_ATTESTATION)?;
    let cert_map = require_object(
        aobj.get("signerCertificate").unwrap_or(&Value::Null),
        "FEDERATED_DR_SIGNER_CERTIFICATE_INVALID",
    )?;
    let c_nb = parse_utc_ts(
        cert_map.get("notBefore"),
        "FEDERATED_DR_SIGNER_WINDOW_INVALID",
    )?;
    let c_exp = parse_utc_ts(
        cert_map.get("expiresAt"),
        "FEDERATED_DR_SIGNER_WINDOW_INVALID",
    )?;
    if signed_ts < c_nb || expires_ts > c_exp {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_SIGNER_WINDOW_INVALID",
        ));
    }
    let now_iso = format_utc_ts(now_ts, "FEDERATED_DR_ATTESTATION_TIMESTAMP_INVALID")?;
    let _ = verify_federation_document(
        attestation,
        cert_map,
        peer_identity,
        DR_DRILL_ATTESTATION_SCHEMA,
        &now_iso,
        PURPOSE_DR_ATTESTATION,
    )?;

    peer_registry.record_dr_attestation(&dest, restore_id, &tid, seq, attestation, now_ts)
}

fn validate_age_recipient(value: Option<&Value>) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("age1") && s.len() >= 14 && s.len() <= 128)
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        .ok_or_else(|| FederationNodeError::new("FEDERATION_RECOVERY_AGE_RECIPIENT_INVALID"))?;
    Ok(s.to_string())
}

fn read_custody_record(
    conn: &Connection,
    peer_fleet_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<CustodyRecordRow> = conn
        .query_row(
            "SELECT peer_fleet_id, peer_root_fingerprint, mode,
                    credential_provider, credential_ref, age_recipient, age_recipient_digest,
                    configured_by, configured_at, updated_at, revision
             FROM federation_custody_capabilities WHERE peer_fleet_id = ?1",
            params![peer_fleet_id],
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
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_CUSTODY_DB_ERROR", e.to_string())
        })?;
    Ok(row.map(
        |(pfid, pfp, mode, cprov, cref, arec, adig, cby, cat, uat, rev)| {
            json!({
                "schema": CUSTODY_CAPABILITY_RECORD_SCHEMA,
                "peerFleetId": pfid,
                "peerRootFingerprint": pfp,
                "mode": mode,
                "credentialProvider": cprov,
                "credentialRef": cref,
                "ageRecipient": arec,
                "ageRecipientDigest": adig,
                "configuredBy": cby,
                "configuredAt": cat,
                "updatedAt": uat,
                "revision": rev,
            })
        },
    ))
}

fn read_copy_record(
    conn: &Connection,
    transfer_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<CopyRecordRow> = conn
        .query_row(
            "SELECT transfer_id, source_fleet_id, destination_fleet_id,
                    policy_id, backup_id, object_set_digest,
                    remote_target_id, remote_receipt_digest, remote_commit_digest,
                    attestation_digest, attestation_sequence, signer_key_id,
                    failure_domain, peer_metadata_json, committed_at, attestation_accepted_at,
                    recorded_at, record_digest, revision, status, local_durability_credit
             FROM federated_copies WHERE transfer_id = ?1",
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
                    r.get(15)?,
                    r.get(16)?,
                    r.get(17)?,
                    r.get(18)?,
                    r.get(19)?,
                    r.get(20)?,
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATED_DURABILITY_DB_ERROR", e.to_string())
        })?;
    let Some((
        tid,
        sfid,
        dfid,
        pid,
        bid,
        odig,
        rtid,
        rrdig,
        rcdig,
        adig,
        aseq,
        skey,
        fdom,
        pmjson,
        cat,
        acc,
        rec_at,
        rdig,
        rev,
        status,
        credit,
    )) = row
    else {
        return Ok(None);
    };
    let peer_meta: Value = serde_json::from_str(&pmjson)
        .map_err(|_| FederationNodeError::new("FEDERATED_DURABILITY_COMMITMENT_INVALID"))?;
    Ok(Some(json!({
        "schema": FEDERATED_COPY_RECORD_SCHEMA,
        "transferId": tid,
        "sourceFleetId": sfid,
        "destinationFleetId": dfid,
        "policyId": pid,
        "backupId": bid,
        "objectSetDigest": odig,
        "remoteTargetId": rtid,
        "remoteReceiptDigest": rrdig,
        "remoteCommitDigest": rcdig,
        "attestationDigest": adig,
        "attestationSequence": aseq,
        "signerKeyId": skey,
        "failureDomain": fdom,
        "peerMetadata": peer_meta,
        "committedAt": cat,
        "attestationAcceptedAt": acc,
        "recordedAt": rec_at,
        "recordDigest": rdig,
        "revision": rev,
        "status": status,
        "localDurabilityCredit": credit != 0,
    })))
}

// Keep unused attestation verifier helper linked & reachable.
#[allow(dead_code)]
fn _attestation_helpers_linked(
    a: &ReplicaAttestation,
    c: &ReplicaVerificationContext<'_>,
) -> Result<(), FederationNodeError> {
    verify_replica_remote_documents(a, c)?;
    verify_replica_attestation(a, c)?;
    Ok(())
}

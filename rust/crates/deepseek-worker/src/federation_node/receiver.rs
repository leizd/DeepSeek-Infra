//! Receiver-owned replica declaration/component staging journal
//! (`federated_replica_receiver.sqlite3`), staged ciphertext verification,
//! and Receipt v4 / Commit v4 S3 publication + signed `ReplicaAttestation`.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use deepseek_federation::attestation::{
    FailureDomainMetadata, MAX_REPLICA_ATTESTATION_LIFETIME_SECONDS, REPLICA_ATTESTATION_SCHEMA,
    failure_domain_from_metadata,
};
use deepseek_federation::{
    OnlineFleetSigner, PURPOSE_REPLICA_ATTESTATION, sign_federation_document,
};
use deepseek_gateway::backup_policy_run_routes::{next_fencing_token, open_scheduler_db};
use deepseek_gateway::backup_target_store::{
    TargetStore, TargetWriterGuard, append_catalog_entry_store, catalog_state_store,
    commit_marker_rel_key, commit_slot_digest, object_rel_key, open_target_store,
    previous_commit_hash_store, receipt_rel_key, record_remote_target_head_store,
    target_generation_store,
};
use deepseek_policy::backup_mirror::fsync_dir;
use deepseek_storage::object_set::{OBJECT_SET_SCHEMA, ObjectInventoryEntry, ObjectSet};
use deepseek_storage::receipt::{
    COMMIT_SCHEMA_VERSION, CommitV4, RECEIPT_SCHEMA_VERSION, ReceiptV4,
    validate_committed_documents,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::journal::{
    FederatedTransferJournal, ROLE_RECEIVER, STATE_GRANT_REQUESTED, STATE_GRANT_VERIFIED,
    STATE_REMOTE_COMMITTED, STATE_REMOTE_VERIFYING, STATE_TRANSFERRING, state_index,
};
use super::trust::{INGRESS_GRANT_STATE_ACTIVE, PeerTrustRegistry};
use super::{
    FederationNodeError, app_error_to_domain, canonical_digest, canonical_json, encode_hex,
    format_utc_ts, now_utc_iso, open_sqlite, parse_utc_ts, plain_sha256_hex, positive_u64,
    random_hex_32, require_object, typed_sha256_str, validate_control, validate_plain_digest,
    validate_typed_digest,
};

pub const REPLICA_DECLARATION_SCHEMA: &str = "federated-replica-object-set-declaration-v1";
pub const REPLICA_COMPONENT_SCHEMA: &str = "federated-replica-component-v1";
pub const STATE_RECEIVING: &str = "RECEIVING";
pub const STATE_VERIFIED: &str = "VERIFIED";
pub const MAX_SOURCE_RECEIPT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_REPLICA_COMPONENTS: usize = 10_000;
const CHUNK_BYTES: usize = 1024 * 1024;

const CREATE_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federated_replica_receiver_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    fleet_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_DECLARATIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federated_replica_declarations (
    transfer_id TEXT PRIMARY KEY,
    declaration_digest TEXT NOT NULL,
    declaration_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('RECEIVING', 'VERIFIED')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    verified_at TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1)
)";

const CREATE_COMPONENTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federated_replica_components (
    transfer_id TEXT NOT NULL,
    ciphertext_digest TEXT NOT NULL,
    ciphertext_size INTEGER NOT NULL CHECK(ciphertext_size > 0),
    is_control INTEGER NOT NULL CHECK(is_control IN (0, 1)),
    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
    grant_id TEXT,
    write_id TEXT,
    object_key TEXT,
    received_at TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(transfer_id, ciphertext_digest),
    UNIQUE(transfer_id, ordinal),
    FOREIGN KEY(transfer_id) REFERENCES federated_replica_declarations(transfer_id)
)";

#[derive(Debug, Clone)]
pub struct StagedComponent {
    pub path: PathBuf,
    pub digest: String,
    pub size: u64,
    pub control: bool,
}

#[derive(Debug, Clone)]
pub struct VerifiedReplicaPackage {
    pub backup_id: String,
    pub policy_id: String,
    pub storage_object_set_digest: String,
    pub control_object_digest: String,
    pub total_bytes: u64,
    pub objects: Vec<ObjectInventoryEntry>,
    pub components: Vec<StagedComponent>,
    pub snapshot_kind: String,
    pub lineage_id: Option<String>,
    pub parent_backup_id: Option<String>,
    pub base_backup_id: Option<String>,
    pub chain_depth: u32,
    pub chunk_protocol: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReplicaCommitOutput {
    pub transfer_id: String,
    pub target_id: String,
    pub receipt: Value,
    pub commit: Value,
    pub receipt_bytes: Vec<u8>,
    pub commit_bytes: Vec<u8>,
    pub fencing_token: i64,
    pub converged: bool,
    pub reconciled: bool,
}

#[derive(Debug, Clone)]
pub struct FederatedReplicaReceiver {
    db_path: PathBuf,
    staging_dir: PathBuf,
    transfer_journal: FederatedTransferJournal,
    peer_registry: PeerTrustRegistry,
}

impl FederatedReplicaReceiver {
    pub fn open(
        db_path: &Path,
        staging_dir: &Path,
        transfer_journal: FederatedTransferJournal,
        peer_registry: PeerTrustRegistry,
    ) -> Result<Self, FederationNodeError> {
        let j_id = canonical_json(
            transfer_journal.local_identity(),
            "FEDERATION_REPLICA_LOCAL_IDENTITY_CONFLICT",
        )?;
        let p_id = canonical_json(
            peer_registry.local_identity(),
            "FEDERATION_REPLICA_LOCAL_IDENTITY_CONFLICT",
        )?;
        if j_id != p_id {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_LOCAL_IDENTITY_CONFLICT",
            ));
        }
        fs::create_dir_all(staging_dir).map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_STAGING_INVALID", e.to_string())
        })?;
        let receiver = Self {
            db_path: db_path.to_path_buf(),
            staging_dir: staging_dir.to_path_buf(),
            transfer_journal,
            peer_registry,
        };
        receiver.ensure_schema()?;
        receiver.bind_identity()?;
        Ok(receiver)
    }

    pub fn transfer_journal(&self) -> &FederatedTransferJournal {
        &self.transfer_journal
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    fn connect(&self) -> Result<Connection, FederationNodeError> {
        open_sqlite(&self.db_path, "FEDERATION_REPLICA_RECEIVER_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_IDENTITY_SQL};
             {CREATE_DECLARATIONS_SQL};
             {CREATE_COMPONENTS_SQL};"
        ))
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })
    }

    fn bind_identity(&self) -> Result<(), FederationNodeError> {
        let local = self.transfer_journal.local_identity();
        let id_json = canonical_json(local, "FEDERATION_REPLICA_RECEIVER_IDENTITY_CONFLICT")?;
        let id_dig = typed_sha256_str(id_json.as_bytes());
        let fleet_id = local
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_fp = local
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bound_at = now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let existing: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT fleet_id, root_fingerprint, identity_digest, identity_json
                 FROM federated_replica_receiver_identity WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federated_replica_receiver_identity (
                        singleton, fleet_id, root_fingerprint, identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                    params![fleet_id, root_fp, id_dig, id_json, bound_at],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                        e.to_string(),
                    )
                })?;
            }
            Some((f, rfp, dig, js)) => {
                if f != fleet_id || rfp != root_fp || dig != id_dig || js != id_json {
                    return Err(FederationNodeError::new(
                        "FEDERATION_REPLICA_RECEIVER_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    fn transfer_record(&self, transfer_id: &str) -> Result<Value, FederationNodeError> {
        let record = self
            .transfer_journal
            .get_transfer(transfer_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        let local_fleet = self.transfer_journal.local_fleet_id();
        if record.get("role").and_then(Value::as_str) != Some(ROLE_RECEIVER)
            || record.get("destinationFleetId").and_then(Value::as_str) != Some(local_fleet)
            || record.get("localFleetId").and_then(Value::as_str) != Some(local_fleet)
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_RECEIVER_FLEET_MISMATCH",
            ));
        }
        Ok(record)
    }

    fn validate_grant_record(
        &self,
        grant: &Value,
        transfer: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let gobj = require_object(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        let grant_id = gobj
            .get("grantId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID"))?;
        let source_fleet = transfer
            .get("sourceFleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let record = self
            .peer_registry
            .get_ingress_grant(grant_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_NOT_FOUND"))?;
        let _ = self.peer_registry.require_active_peer(source_fleet)?;

        let supplied_dig = canonical_digest(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        let rec_grant = record.get("grant").unwrap_or(&Value::Null);
        if record.get("grantDigest").and_then(Value::as_str) != Some(supplied_dig.as_str())
            || canonical_json(rec_grant, "FEDERATION_INGRESS_GRANT_IDENTITY_CONFLICT")?
                != canonical_json(grant, "FEDERATION_INGRESS_GRANT_IDENTITY_CONFLICT")?
        {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_IDENTITY_CONFLICT",
            ));
        }
        for field in [
            "sourceFleetId",
            "destinationFleetId",
            "transferId",
            "policyId",
            "backupId",
            "objectSetDigest",
        ] {
            let expected = transfer.get(field).and_then(Value::as_str);
            if record.get(field).and_then(Value::as_str) != expected
                || gobj.get(field).and_then(Value::as_str) != expected
            {
                return Err(FederationNodeError::new(
                    "FEDERATION_INGRESS_GRANT_BINDING_MISMATCH",
                ));
            }
        }
        let issued = parse_utc_ts(
            record.get("issuedAt"),
            "FEDERATION_INGRESS_TIMESTAMP_INVALID",
        )?;
        let expires = parse_utc_ts(
            record.get("expiresAt"),
            "FEDERATION_INGRESS_TIMESTAMP_INVALID",
        )?;
        if now_ts < issued {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_FROM_FUTURE",
            ));
        }
        if now_ts >= expires {
            return Err(FederationNodeError::new("FEDERATION_INGRESS_GRANT_EXPIRED"));
        }
        if record.get("state").and_then(Value::as_str) != Some(INGRESS_GRANT_STATE_ACTIVE) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_NOT_ACTIVE",
            ));
        }
        Ok(record)
    }

    pub fn declare_object_set(
        &self,
        grant: &Value,
        transfer_id: &str,
        source_receipt: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let transfer = self.transfer_record(transfer_id)?;
        let grant_record = self.validate_grant_record(grant, &transfer, now_ts)?;
        let receipt = require_object(source_receipt, "FEDERATION_REPLICA_SOURCE_RECEIPT_INVALID")?;
        let receipt_json =
            canonical_json(source_receipt, "FEDERATION_REPLICA_SOURCE_RECEIPT_INVALID")?;
        if receipt_json.len() > MAX_SOURCE_RECEIPT_BYTES {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_SOURCE_RECEIPT_TOO_LARGE",
            ));
        }
        let ver = receipt.get("schemaVersion");
        if ver
            .is_none_or(|v| v.is_boolean() || v.as_u64() != Some(u64::from(RECEIPT_SCHEMA_VERSION)))
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_RECEIPT_VERSION_INVALID",
            ));
        }
        if receipt.get("storageProtocol").and_then(Value::as_str) != Some(OBJECT_SET_SCHEMA) {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_STORAGE_PROTOCOL_INVALID",
            ));
        }
        if receipt.get("backupId") != transfer.get("backupId")
            || receipt.get("policyId") != transfer.get("policyId")
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_RECEIPT_IDENTITY_MISMATCH",
            ));
        }
        if receipt.get("creationVerified").and_then(Value::as_bool) != Some(true) {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_SOURCE_CREATION_UNVERIFIED",
            ));
        }
        let storage_digest = validate_plain_digest(
            receipt.get("objectSetDigest"),
            "FEDERATION_REPLICA_STORAGE_OBJECT_SET_DIGEST_INVALID",
        )?;
        let expected_fed_digest = format!("sha256:{storage_digest}");
        if transfer.get("objectSetDigest").and_then(Value::as_str)
            != Some(expected_fed_digest.as_str())
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_OBJECT_SET_DIGEST_MISMATCH",
            ));
        }
        let control_digest = validate_plain_digest(
            receipt.get("controlObjectDigest"),
            "FEDERATION_REPLICA_CONTROL_OBJECT_INVALID",
        )?;
        let raw_objects = receipt
            .get("objects")
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty() && arr.len() <= MAX_REPLICA_COMPONENTS)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_COUNT_INVALID")
            })?;
        if !raw_objects
            .iter()
            .any(|item| item.get("digest").and_then(Value::as_str) == Some(control_digest.as_str()))
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_CONTROL_OBJECT_INVALID",
            ));
        }
        let objects: Vec<ObjectInventoryEntry> =
            serde_json::from_value(Value::Array(raw_objects.clone())).map_err(|_| {
                FederationNodeError::new("FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID")
            })?;
        let obj_set = ObjectSet::try_new(objects.clone())
            .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID"))?;
        if obj_set.compute_digest() != storage_digest {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID",
            ));
        }
        if objects.iter().any(|o| o.size == 0) {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_COMPONENT_SIZE_INVALID",
            ));
        }
        let total_bytes = obj_set
            .total_size()
            .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID"))?;
        let receipt_size = positive_u64(
            receipt.get("size"),
            "FEDERATION_REPLICA_RECEIPT_SIZE_MISMATCH",
        )?;
        if receipt_size != total_bytes {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_RECEIPT_SIZE_MISMATCH",
            ));
        }
        let max_bytes = grant_record
            .get("maxBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if total_bytes > max_bytes {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_MAX_BYTES_EXCEEDED",
            ));
        }

        let manifest = extract_receipt_manifest(receipt)?;
        let norm_objects: Vec<Value> = objects
            .iter()
            .map(|o| {
                json!({
                    "digest": o.digest,
                    "size": o.size,
                })
            })
            .collect();
        let declaration = json!({
            "schema": REPLICA_DECLARATION_SCHEMA,
            "transferId": transfer.get("transferId").cloned().unwrap_or(Value::Null),
            "sourceFleetId": transfer.get("sourceFleetId").cloned().unwrap_or(Value::Null),
            "destinationFleetId": transfer.get("destinationFleetId").cloned().unwrap_or(Value::Null),
            "policyId": transfer.get("policyId").cloned().unwrap_or(Value::Null),
            "backupId": transfer.get("backupId").cloned().unwrap_or(Value::Null),
            "storageProtocol": OBJECT_SET_SCHEMA,
            "objectSetDigest": transfer.get("objectSetDigest").cloned().unwrap_or(Value::Null),
            "storageObjectSetDigest": storage_digest,
            "controlObjectDigest": control_digest,
            "objects": norm_objects,
            "receiptManifest": manifest,
            "creationVerified": true,
            "totalBytes": total_bytes,
        });
        let declaration_json =
            canonical_json(&declaration, "FEDERATION_REPLICA_CANONICAL_PAYLOAD_INVALID")?;
        let declaration_digest = typed_sha256_str(declaration_json.as_bytes());
        let timestamp = format_utc_ts(now_ts, "FEDERATION_REPLICA_TIMESTAMP_INVALID")?;

        let mut ordered = objects.clone();
        ordered.sort_by(|a, b| {
            let ac = a.digest == control_digest;
            let bc = b.digest == control_digest;
            ac.cmp(&bc).then_with(|| a.digest.cmp(&b.digest))
        });

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        if let Some(existing) = read_declaration_row(&tx, transfer_id)? {
            let ex_dig = existing
                .get("declarationDigest")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if ex_dig != declaration_digest {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_DECLARATION_IDENTITY_CONFLICT",
                ));
            }
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO federated_replica_declarations (
                transfer_id, declaration_digest, declaration_json, state,
                created_at, updated_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, 1)",
            params![
                transfer_id,
                declaration_digest,
                declaration_json,
                STATE_RECEIVING,
                timestamp,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;

        for (ordinal, item) in ordered.iter().enumerate() {
            tx.execute(
                "INSERT INTO federated_replica_components (
                    transfer_id, ciphertext_digest, ciphertext_size,
                    is_control, ordinal, revision
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                params![
                    transfer_id,
                    item.digest,
                    item.size as i64,
                    i64::from(item.digest == control_digest),
                    ordinal as i64,
                ],
            )
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        }
        let created = read_declaration_row(&tx, transfer_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_DECLARATION_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
        Ok(created)
    }

    pub fn list_components(&self, transfer_id: &str) -> Result<Vec<Value>, FederationNodeError> {
        let _ = self.transfer_record(transfer_id)?;
        let conn = self.connect()?;
        read_components(&conn, transfer_id)
    }

    pub fn component_path(
        &self,
        transfer_id: &str,
        ciphertext_digest: &str,
    ) -> Result<PathBuf, FederationNodeError> {
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let transfer_hex = tid
            .strip_prefix("sha256:")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"))?;
        let digest = validate_plain_digest(
            Some(&Value::String(ciphertext_digest.to_string())),
            "FEDERATION_REPLICA_COMPONENT_DIGEST_INVALID",
        )?;
        Ok(self
            .staging_dir
            .join(transfer_hex)
            .join("objects")
            .join("sha256")
            .join(&digest[..2])
            .join(format!("{digest}.age")))
    }

    pub fn receive_component_reader<R: Read>(
        &self,
        grant: &Value,
        transfer_id: &str,
        component_digest: &str,
        write_id: &str,
        mut reader: R,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let transfer = self.transfer_record(transfer_id)?;
        let grant_record = self.validate_grant_record(grant, &transfer, now_ts)?;
        let digest = validate_plain_digest(
            Some(&Value::String(component_digest.to_string())),
            "FEDERATION_REPLICA_COMPONENT_DIGEST_INVALID",
        )?;
        let grant_id = grant_record
            .get("grantId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let allowed_prefix = grant_record
            .get("allowedObjectPrefix")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let existing = self
            .list_components(transfer_id)?
            .into_iter()
            .find(|c| c.get("ciphertextDigest").and_then(Value::as_str) == Some(digest.as_str()))
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_NOT_DECLARED"))?;
        let expected_size = existing
            .get("ciphertextSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let object_key = format!(
            "{allowed_prefix}objects/sha256/{}/{}.age",
            &digest[..2],
            digest
        );
        if existing.get("receivedAt").is_some_and(|v| !v.is_null())
            && (existing.get("grantId").and_then(Value::as_str) != Some(grant_id.as_str())
                || existing.get("writeId").and_then(Value::as_str) != Some(write_id))
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_COMPONENT_WRITE_REPLAY",
            ));
        }

        let reservation = self
            .peer_registry
            .authorize_ingress_write(&grant_id, write_id, &object_key, expected_size, now_ts)
            .map_err(|e| {
                if e.code == "FEDERATION_INGRESS_OBJECT_WRITE_IDENTITY_CONFLICT"
                    || e.code == "FEDERATION_INGRESS_OBJECT_KEY_REPLAY"
                    || e.code == "FEDERATION_INGRESS_WRITE_REPLAY"
                {
                    FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_WRITE_REPLAY")
                } else {
                    e
                }
            })?;
        if reservation.get("objectKey").and_then(Value::as_str) != Some(object_key.as_str())
            || reservation.get("byteCount").and_then(Value::as_u64) != Some(expected_size)
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_WRITE_RESERVATION_INVALID",
            ));
        }

        let destination = self.component_path(transfer_id, &digest)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_STAGING_INVALID",
                    e.to_string(),
                )
            })?;
        }
        let nonce = random_hex_32()?;
        let tmp_name = format!(".{digest}.{nonce}.part");
        let temporary = destination
            .parent()
            .unwrap_or(&self.staging_dir)
            .join(tmp_name);

        let write_result: Result<(), FederationNodeError> = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_STAGING_INVALID",
                        e.to_string(),
                    )
                })?;
            let mut buf = vec![0u8; CHUNK_BYTES];
            let mut observed_size: u64 = 0;
            let mut hasher = Sha256::new();
            loop {
                let n = reader.read(&mut buf).map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_COMPONENT_STREAM_INVALID",
                        e.to_string(),
                    )
                })?;
                if n == 0 {
                    break;
                }
                observed_size = observed_size.saturating_add(n as u64);
                if observed_size > expected_size {
                    return Err(FederationNodeError::new(
                        "FEDERATION_REPLICA_COMPONENT_SIZE_MISMATCH",
                    ));
                }
                hasher.update(&buf[..n]);
                file.write_all(&buf[..n]).map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_STAGING_INVALID",
                        e.to_string(),
                    )
                })?;
            }
            file.sync_all().map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_STAGING_INVALID",
                    e.to_string(),
                )
            })?;
            drop(file);
            if observed_size != expected_size {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_COMPONENT_SIZE_MISMATCH",
                ));
            }
            let actual_digest = encode_hex(&hasher.finalize());
            if actual_digest != digest {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_COMPONENT_DIGEST_MISMATCH",
                ));
            }
            if destination.exists() {
                if !verify_staged_file(&destination, expected_size, &digest) {
                    return Err(FederationNodeError::new(
                        "FEDERATION_REPLICA_STAGED_COMPONENT_CONFLICT",
                    ));
                }
            } else {
                fs::rename(&temporary, &destination).map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_STAGING_INVALID",
                        e.to_string(),
                    )
                })?;
                if let Some(parent) = destination.parent() {
                    fsync_dir(parent);
                }
            }
            if !verify_staged_file(&destination, expected_size, &digest) {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_STAGED_COMPONENT_INVALID",
                ));
            }
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        write_result?;

        let timestamp = format_utc_ts(now_ts, "FEDERATION_REPLICA_TIMESTAMP_INVALID")?;
        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        let cur = read_component_row(&tx, transfer_id, &digest)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_NOT_DECLARED"))?;
        if cur.get("receivedAt").is_some_and(|v| !v.is_null()) {
            if cur.get("grantId").and_then(Value::as_str) != Some(grant_id.as_str())
                || cur.get("writeId").and_then(Value::as_str) != Some(write_id)
            {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_COMPONENT_WRITE_REPLAY",
                ));
            }
            return Ok(cur);
        }
        tx.execute(
            "UPDATE federated_replica_components
             SET grant_id = ?1, write_id = ?2, object_key = ?3, received_at = ?4, revision = revision + 1
             WHERE transfer_id = ?5 AND ciphertext_digest = ?6 AND received_at IS NULL",
            params![grant_id, write_id, object_key, timestamp, transfer_id, digest],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
        tx.execute(
            "UPDATE federated_replica_declarations
             SET updated_at = ?1, revision = revision + 1
             WHERE transfer_id = ?2",
            params![timestamp, transfer_id],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
        let updated = read_component_row(&tx, transfer_id, &digest)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_NOT_DECLARED"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
        Ok(updated)
    }

    pub fn assemble_verified_package(
        &self,
        transfer_id: &str,
    ) -> Result<VerifiedReplicaPackage, FederationNodeError> {
        let transfer = self.transfer_record(transfer_id)?;
        let conn = self.connect()?;
        let declaration = read_declaration_row(&conn, transfer_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_DECLARATION_NOT_FOUND"))?;
        let components = read_components(&conn, transfer_id)?;
        drop(conn);
        if components.is_empty()
            || components
                .iter()
                .any(|c| !c.get("receivedAt").is_some_and(|v| !v.is_null()))
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_OBJECT_SET_INCOMPLETE",
            ));
        }

        let mut staged = Vec::with_capacity(components.len());
        let mut inventory = Vec::with_capacity(components.len());
        for c in &components {
            let digest = c
                .get("ciphertextDigest")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let size = c.get("ciphertextSize").and_then(Value::as_u64).unwrap_or(0);
            let control = c.get("control").and_then(Value::as_bool).unwrap_or(false);
            let path = self.component_path(transfer_id, &digest)?;
            if !verify_staged_file(&path, size, &digest) {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_STAGED_COMPONENT_INVALID",
                ));
            }
            staged.push(StagedComponent {
                path,
                digest: digest.clone(),
                size,
                control,
            });
            inventory.push(ObjectInventoryEntry { digest, size });
        }

        let obj_set = ObjectSet::try_new(inventory.clone())
            .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID"))?;
        let storage_digest = declaration
            .get("storageObjectSetDigest")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if obj_set.compute_digest() != storage_digest {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_OBJECT_SET_DIGEST_MISMATCH",
            ));
        }
        let control_digest = declaration
            .get("controlObjectDigest")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !staged
            .iter()
            .any(|s| s.control && s.digest == control_digest)
        {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_CONTROL_OBJECT_INVALID",
            ));
        }
        let total_bytes = obj_set
            .total_size()
            .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_OBJECT_INVENTORY_INVALID"))?;

        let manifest = declaration
            .get("receiptManifest")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_RECEIPT_MANIFEST_INVALID")
            })?;
        let snap = manifest
            .get("snapshot")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_RECEIPT_MANIFEST_INVALID")
            })?;
        let snapshot_kind = snap
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_SNAPSHOT_KIND_INVALID"))?
            .to_string();
        let chain_depth = snap
            .get("chainDepth")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_LINEAGE_INVALID"))?;

        let opt_str = |k: &str| snap.get(k).and_then(Value::as_str).map(ToOwned::to_owned);

        let verified_at = now_utc_iso()?;
        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_RECEIVER_DB_ERROR",
                    e.to_string(),
                )
            })?;
        tx.execute(
            "UPDATE federated_replica_declarations
             SET state = ?1, verified_at = ?2, updated_at = ?2, revision = revision + 1
             WHERE transfer_id = ?3 AND state = ?4",
            params![STATE_VERIFIED, verified_at, transfer_id, STATE_RECEIVING],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;

        Ok(VerifiedReplicaPackage {
            backup_id: transfer
                .get("backupId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            policy_id: transfer
                .get("policyId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            storage_object_set_digest: storage_digest,
            control_object_digest: control_digest,
            total_bytes,
            objects: obj_set.objects().to_vec(),
            components: staged,
            snapshot_kind,
            lineage_id: opt_str("lineageId"),
            parent_backup_id: opt_str("parentBackupId"),
            base_backup_id: opt_str("baseBackupId"),
            chain_depth,
            chunk_protocol: opt_str("chunkProtocol"),
        })
    }
}

pub fn commit_federated_replica(
    receiver: &FederatedReplicaReceiver,
    transfer_id: &str,
    target_id: &str,
    owner_instance_id: &str,
    now_ts: i64,
    workspace_root: &Path,
) -> Result<ReplicaCommitOutput, FederationNodeError> {
    if owner_instance_id.trim().is_empty() || owner_instance_id != owner_instance_id.trim() {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_OWNER_INSTANCE_INVALID",
        ));
    }
    let package = receiver.assemble_verified_package(transfer_id)?;
    let mut transfer = receiver
        .transfer_journal()
        .get_transfer(transfer_id)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
    if transfer.get("objectSetDigest").and_then(Value::as_str)
        != Some(format!("sha256:{}", package.storage_object_set_digest).as_str())
    {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_OBJECT_SET_DIGEST_MISMATCH",
        ));
    }

    let store = open_target_store(target_id, true)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_TARGET_UNAVAILABLE"))?;
    if store.target_id() != target_id {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_TARGET_IDENTITY_INVALID",
        ));
    }
    if store.kind() != "s3" || store.filesystem_root().is_some() {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_PROVIDER_TARGET_REQUIRED",
        ));
    }

    let components = receiver.list_components(transfer_id)?;
    transfer = advance_to_remote_verifying(
        receiver.transfer_journal(),
        transfer,
        &components,
        target_id,
        now_ts,
    )?;

    let sched_conn = open_scheduler_db(workspace_root)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
    let fencing_token = next_fencing_token(&sched_conn)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
    let transfer_hex = transfer_id
        .strip_prefix("sha256:")
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"))?;
    let run_id = format!("fed-replica-{transfer_hex}");
    let schedule_slot = format!("federation/replica/{transfer_id}");

    let mut guard = TargetWriterGuard::acquire_for_run(
        &store,
        run_id.clone(),
        owner_instance_id.to_string(),
        fencing_token,
    )
    .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;

    let existing = read_existing_commit(&store, &package, &run_id, &schedule_slot)?;
    let (receipt_v4, commit_v4, receipt_bytes, commit_bytes, converged, reconciled) =
        if let Some(found) = existing {
            (
                found.receipt,
                found.commit,
                found.receipt_bytes,
                found.commit_bytes,
                true,
                true,
            )
        } else {
            guard
                .renew()
                .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
            for comp in &package.components {
                let rel_key = object_rel_key(&comp.digest);
                let data = fs::read(&comp.path).map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED",
                        e.to_string(),
                    )
                })?;
                if data.len() as u64 != comp.size || plain_sha256_hex(&data) != comp.digest {
                    return Err(FederationNodeError::new(
                        "FEDERATION_REPLICA_STAGED_COMPONENT_INVALID",
                    ));
                }
                store
                    .put_bytes_if_absent(
                        &rel_key,
                        &data,
                        Some(&comp.digest),
                        "application/octet-stream",
                    )
                    .map_err(|e| {
                        app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED")
                    })?;
            }
            guard
                .renew()
                .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;

            let created_at = format_utc_ts(now_ts, "FEDERATION_REPLICA_TIMESTAMP_INVALID")?;
            let receipt = ReceiptV4 {
                backup_id: package.backup_id.clone(),
                chain_depth: package.chain_depth,
                chunk_protocol: package.chunk_protocol.clone(),
                control_object_digest: package.control_object_digest.clone(),
                created_at,
                creation_verified: true,
                lineage_id: package.lineage_id.clone(),
                object_set_digest: package.storage_object_set_digest.clone(),
                objects: package.objects.clone(),
                parent_backup_id: package.parent_backup_id.clone(),
                pinned: false,
                policy_id: package.policy_id.clone(),
                run_id: run_id.clone(),
                schedule_slot: schedule_slot.clone(),
                schema_version: RECEIPT_SCHEMA_VERSION,
                size: package.total_bytes,
                snapshot_kind: package.snapshot_kind.clone(),
                storage_protocol: OBJECT_SET_SCHEMA.to_string(),
                target_id: target_id.to_string(),
                base_backup_id: package.base_backup_id.clone(),
            };
            receipt.validate().map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED",
                    e.to_string(),
                )
            })?;
            let rbytes = receipt.canonical_bytes().map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED",
                    e.to_string(),
                )
            })?;
            let rdigest = plain_sha256_hex(&rbytes);
            let rkey = receipt_rel_key(&package.backup_id);
            store
                .put_bytes_if_absent(&rkey, &rbytes, Some(&rdigest), "application/json")
                .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;

            let next_gen = u64::try_from(target_generation_store(&store).max(0) + 1)
                .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
            let prev_hash = previous_commit_hash_store(&store);
            let sdigest = commit_slot_digest(&schedule_slot);
            let mut commit = CommitV4 {
                backup_id: package.backup_id.clone(),
                commit_hash: String::new(),
                control_object_digest: package.control_object_digest.clone(),
                fencing_token: u64::try_from(fencing_token).map_err(|_| {
                    FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMMIT_FAILED")
                })?,
                object_set_digest: package.storage_object_set_digest.clone(),
                policy_id: package.policy_id.clone(),
                previous_commit_hash: prev_hash,
                receipt_digest: rdigest,
                run_id: run_id.clone(),
                schedule_slot: schedule_slot.clone(),
                schema_version: COMMIT_SCHEMA_VERSION,
                slot_digest: sdigest,
                storage_protocol: OBJECT_SET_SCHEMA.to_string(),
                target_generation: next_gen,
            };
            commit.commit_hash = commit.compute_hash().map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED",
                    e.to_string(),
                )
            })?;
            let cbytes = commit.canonical_bytes().map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED",
                    e.to_string(),
                )
            })?;
            let cdigest = plain_sha256_hex(&cbytes);
            let ckey = commit_marker_rel_key(&package.policy_id, &schedule_slot);
            store
                .put_bytes_if_absent(&ckey, &cbytes, Some(&cdigest), "application/json")
                .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
            record_remote_target_head_store(&store, next_gen as i64, &commit.commit_hash)
                .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;

            validate_committed_documents(&rbytes, &cbytes).map_err(|e| {
                FederationNodeError::with_message(
                    "FEDERATION_REPLICA_REMOTE_COMMIT_BINDING_INVALID",
                    e.to_string(),
                )
            })?;
            (receipt, commit, rbytes, cbytes, true, false)
        };

    let receipt_val = serde_json::to_value(&receipt_v4)
        .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
    let commit_val = serde_json::to_value(&commit_v4)
        .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;

    let existing_cat = catalog_state_store(&store)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_RESULT_UNKNOWN"))?;
    if !existing_cat.contains_key(&package.backup_id) {
        append_catalog_entry_store(
            &store,
            "receipt",
            &receipt_val,
            &mut guard,
            &receipt_v4.created_at,
        )
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_RESULT_UNKNOWN"))?;
    }
    guard.release();

    let created_ts = parse_utc_ts(
        Some(&Value::String(receipt_v4.created_at.clone())),
        "FEDERATION_REPLICA_TIMESTAMP_INVALID",
    )?;
    let commit_ts = now_ts.max(created_ts);
    let rdig = typed_sha256_str(&receipt_bytes);
    let cdig = typed_sha256_str(&commit_bytes);
    let expected_details = json!({
        "targetId": target_id,
        "backupId": package.backup_id,
        "objectSetDigest": format!("sha256:{}", package.storage_object_set_digest),
        "remoteReceiptDigest": rdig,
        "remoteCommitDigest": cdig,
    });
    if transfer.get("state").and_then(Value::as_str) == Some(STATE_REMOTE_VERIFYING) {
        let rev = transfer
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        receiver.transfer_journal().advance_transfer(
            transfer_id,
            rev,
            STATE_REMOTE_COMMITTED,
            &expected_details,
            commit_ts,
        )?;
    }

    Ok(ReplicaCommitOutput {
        transfer_id: transfer_id.to_string(),
        target_id: target_id.to_string(),
        receipt: receipt_val,
        commit: commit_val,
        receipt_bytes,
        commit_bytes,
        fencing_token: commit_v4.fencing_token as i64,
        converged,
        reconciled,
    })
}

pub fn issue_replica_attestation(
    signer: &OnlineFleetSigner,
    peer_registry: &PeerTrustRegistry,
    transfer_journal: &FederatedTransferJournal,
    commit_out: &ReplicaCommitOutput,
    failure_domain_metadata: &FailureDomainMetadata,
    sequence: u64,
    signed_ts: i64,
) -> Result<Value, FederationNodeError> {
    if sequence < 1 {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_ATTESTATION_SEQUENCE_INVALID",
        ));
    }
    let expires_ts = signed_ts + MAX_REPLICA_ATTESTATION_LIFETIME_SECONDS;
    let cert = peer_registry.require_local_signer(
        signer,
        signed_ts,
        expires_ts,
        PURPOSE_REPLICA_ATTESTATION,
    )?;
    let transfer = transfer_journal
        .get_transfer(&commit_out.transfer_id)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
    let failure_domain = failure_domain_from_metadata(failure_domain_metadata)?;
    let committed_at = commit_out
        .receipt
        .get("createdAt")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_TIMESTAMP_INVALID")
        })?
        .to_string();
    let signed_at = format_utc_ts(
        signed_ts,
        "FEDERATION_REPLICA_ATTESTATION_TIMESTAMP_INVALID",
    )?;
    let expires_at = format_utc_ts(
        expires_ts,
        "FEDERATION_REPLICA_ATTESTATION_TIMESTAMP_INVALID",
    )?;

    let payload = json!({
        "schema": REPLICA_ATTESTATION_SCHEMA,
        "fleetId": signer.fleet_id(),
        "transferId": commit_out.transfer_id,
        "sourceFleetId": transfer.get("sourceFleetId").cloned().unwrap_or(Value::Null),
        "destinationFleetId": transfer.get("destinationFleetId").cloned().unwrap_or(Value::Null),
        "backupId": transfer.get("backupId").cloned().unwrap_or(Value::Null),
        "objectSetDigest": transfer.get("objectSetDigest").cloned().unwrap_or(Value::Null),
        "remoteTargetId": commit_out.target_id,
        "remoteReceiptDigest": typed_sha256_str(&commit_out.receipt_bytes),
        "remoteCommitDigest": typed_sha256_str(&commit_out.commit_bytes),
        "failureDomain": failure_domain,
        "committedAt": committed_at,
        "sequence": sequence,
        "signerCertificate": Value::Object(cert),
        "signedAt": signed_at,
        "expiresAt": expires_at,
    });
    sign_federation_document(signer, &payload, Some(PURPOSE_REPLICA_ATTESTATION))
        .map_err(FederationNodeError::from)
}

struct ExistingCommit {
    receipt: ReceiptV4,
    commit: CommitV4,
    receipt_bytes: Vec<u8>,
    commit_bytes: Vec<u8>,
}

fn read_existing_commit(
    store: &TargetStore,
    package: &VerifiedReplicaPackage,
    run_id: &str,
    schedule_slot: &str,
) -> Result<Option<ExistingCommit>, FederationNodeError> {
    let rkey = receipt_rel_key(&package.backup_id);
    let ckey = commit_marker_rel_key(&package.policy_id, schedule_slot);
    let rbytes_opt = store
        .get_bytes(&rkey, 0, None)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
    let cbytes_opt = store
        .get_bytes(&ckey, 0, None)
        .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?;
    let (Some(rbytes), Some(cbytes)) = (rbytes_opt, cbytes_opt) else {
        return Ok(None);
    };
    let (receipt, commit) = validate_committed_documents(&rbytes, &cbytes).map_err(|e| {
        FederationNodeError::with_message(
            "FEDERATION_REPLICA_REMOTE_COMMIT_BINDING_INVALID",
            e.to_string(),
        )
    })?;
    if receipt.run_id != run_id
        || receipt.schedule_slot != schedule_slot
        || receipt.target_id != store.target_id()
        || receipt.backup_id != package.backup_id
        || receipt.policy_id != package.policy_id
        || receipt.object_set_digest != package.storage_object_set_digest
    {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_REMOTE_COMMIT_STATE_CONFLICT",
        ));
    }
    for comp in &package.components {
        let meta = store
            .stat(&object_rel_key(&comp.digest))
            .map_err(|e| app_error_to_domain(&e, "FEDERATION_REPLICA_REMOTE_COMMIT_FAILED"))?
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMPONENT_MISSING")
            })?;
        if meta.size != comp.size {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_REMOTE_COMPONENT_INVALID",
            ));
        }
    }
    Ok(Some(ExistingCommit {
        receipt,
        commit,
        receipt_bytes: rbytes,
        commit_bytes: cbytes,
    }))
}

fn advance_to_remote_verifying(
    journal: &FederatedTransferJournal,
    mut transfer: Value,
    components: &[Value],
    target_id: &str,
    now_ts: i64,
) -> Result<Value, FederationNodeError> {
    let grant_ids: Vec<String> = components
        .iter()
        .filter_map(|c| {
            c.get("grantId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let total_bytes: u64 = components
        .iter()
        .filter_map(|c| c.get("ciphertextSize").and_then(Value::as_u64))
        .sum();
    let steps = [
        (
            STATE_GRANT_REQUESTED,
            json!({
                "requestKind": "REMOTE_CUSTODY",
                "transferId": transfer.get("transferId").cloned().unwrap_or(Value::Null),
            }),
        ),
        (
            STATE_GRANT_VERIFIED,
            json!({
                "grantIds": grant_ids,
                "objectSetDigest": transfer.get("objectSetDigest").cloned().unwrap_or(Value::Null),
            }),
        ),
        (
            STATE_TRANSFERRING,
            json!({
                "componentCount": components.len(),
                "ciphertextBytes": total_bytes,
            }),
        ),
        (
            STATE_REMOTE_VERIFYING,
            json!({
                "targetId": target_id,
                "storageProtocol": OBJECT_SET_SCHEMA,
            }),
        ),
    ];
    let target_idx = state_index(STATE_REMOTE_VERIFYING).unwrap_or(4);
    for (next_state, details) in steps {
        let cur_state = transfer
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let cur_idx = state_index(cur_state).unwrap_or(0);
        let step_idx = state_index(next_state).unwrap_or(0);
        if cur_idx >= target_idx {
            break;
        }
        if cur_idx >= step_idx {
            continue;
        }
        let rev = transfer
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        transfer = journal.advance_transfer(
            transfer
                .get("transferId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            rev,
            next_state,
            &details,
            now_ts,
        )?;
    }
    Ok(transfer)
}

fn extract_receipt_manifest(
    receipt: &serde_json::Map<String, Value>,
) -> Result<Value, FederationNodeError> {
    let snapshot_kind = receipt
        .get("snapshotKind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_SNAPSHOT_KIND_INVALID"))?;
    let depth_val = receipt
        .get("chainDepth")
        .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_LINEAGE_INVALID"))?;
    if depth_val.is_boolean() {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_LINEAGE_INVALID",
        ));
    }
    let chain_depth = depth_val
        .as_u64()
        .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_LINEAGE_INVALID"))?;

    let opt_str = |key: &str| -> Result<Option<String>, FederationNodeError> {
        match receipt.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
            _ => Err(FederationNodeError::new(
                "FEDERATION_REPLICA_LINEAGE_INVALID",
            )),
        }
    };
    let lineage_id = opt_str("lineageId")?;
    let parent_backup_id = opt_str("parentBackupId")?;
    let base_backup_id = opt_str("baseBackupId")?;
    let chunk_protocol = opt_str("chunkProtocol")?;

    let mut manifest = serde_json::Map::new();
    manifest.insert(
        "snapshotKind".to_string(),
        Value::String(snapshot_kind.to_string()),
    );
    if let Some(cp) = &chunk_protocol {
        manifest.insert("chunkProtocol".to_string(), Value::String(cp.clone()));
    }
    manifest.insert(
        "snapshot".to_string(),
        json!({
            "kind": snapshot_kind,
            "lineageId": lineage_id,
            "parentBackupId": parent_backup_id,
            "baseBackupId": base_backup_id,
            "chainDepth": chain_depth,
            "chunkProtocol": chunk_protocol,
        }),
    );
    Ok(Value::Object(manifest))
}

fn verify_staged_file(path: &Path, expected_size: u64, expected_digest: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_size {
        return false;
    }
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        let Ok(n) = f.read(&mut buf) else {
            return false;
        };
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    encode_hex(&hasher.finalize()) == expected_digest
}

fn read_declaration_row(
    conn: &Connection,
    transfer_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<(String, String, String, String, String, Option<String>, i64)> = conn
        .query_row(
            "SELECT declaration_digest, declaration_json, state, created_at, updated_at, verified_at, revision
             FROM federated_replica_declarations WHERE transfer_id = ?1",
            params![transfer_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
    let Some((ddig, djson, state, cat, uat, vat, rev)) = row else {
        return Ok(None);
    };
    let mut decl: serde_json::Map<String, Value> = serde_json::from_str(&djson).map_err(|_| {
        FederationNodeError::new("FEDERATION_REPLICA_DECLARATION_COMMITMENT_INVALID")
    })?;
    let recomputed = canonical_digest(
        &Value::Object(decl.clone()),
        "FEDERATION_REPLICA_DECLARATION_COMMITMENT_INVALID",
    )?;
    if recomputed != ddig {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_DECLARATION_COMMITMENT_INVALID",
        ));
    }
    decl.insert("declarationDigest".to_string(), Value::String(ddig));
    decl.insert("state".to_string(), Value::String(state));
    decl.insert("createdAt".to_string(), Value::String(cat));
    decl.insert("updatedAt".to_string(), Value::String(uat));
    decl.insert(
        "verifiedAt".to_string(),
        vat.map(Value::String).unwrap_or(Value::Null),
    );
    decl.insert("revision".to_string(), json!(rev));
    Ok(Some(Value::Object(decl)))
}

fn read_component_row(
    conn: &Connection,
    transfer_id: &str,
    digest: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<(
        String,
        String,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    )> = conn
        .query_row(
            "SELECT transfer_id, ciphertext_digest, ciphertext_size, is_control, ordinal,
                    grant_id, write_id, object_key, received_at, revision
             FROM federated_replica_components
             WHERE transfer_id = ?1 AND ciphertext_digest = ?2",
            params![transfer_id, digest],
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
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
    Ok(row.map(component_to_json))
}

fn read_components(
    conn: &Connection,
    transfer_id: &str,
) -> Result<Vec<Value>, FederationNodeError> {
    let mut stmt = conn
        .prepare(
            "SELECT transfer_id, ciphertext_digest, ciphertext_size, is_control, ordinal,
                    grant_id, write_id, object_key, received_at, revision
             FROM federated_replica_components WHERE transfer_id = ?1 ORDER BY ordinal",
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
    let rows = stmt
        .query_map(params![transfer_id], |r| {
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
            ))
        })
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(component_to_json(item.map_err(|e| {
            FederationNodeError::with_message("FEDERATION_REPLICA_RECEIVER_DB_ERROR", e.to_string())
        })?));
    }
    Ok(out)
}

fn component_to_json(
    (tid, cdig, csize, is_ctrl, ord, gid, wid, okey, rec_at, rev): (
        String,
        String,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    ),
) -> Value {
    json!({
        "schema": REPLICA_COMPONENT_SCHEMA,
        "transferId": tid,
        "ciphertextDigest": cdig,
        "ciphertextSize": csize,
        "control": is_ctrl != 0,
        "ordinal": ord,
        "grantId": gid,
        "writeId": wid,
        "objectKey": okey,
        "receivedAt": rec_at,
        "revision": rev,
    })
}

pub fn normalize_failure_domain_metadata(
    value: &Value,
) -> Result<FailureDomainMetadata, FederationNodeError> {
    let map = require_object(
        value,
        "FEDERATION_REPLICA_ATTESTATION_FAILURE_DOMAIN_METADATA_INVALID",
    )?;
    let keys: HashSet<&str> = map.keys().map(String::as_str).collect();
    let expected: HashSet<&str> = ["jurisdiction", "provider", "region", "siteClass"]
        .into_iter()
        .collect();
    if keys != expected {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_ATTESTATION_FAILURE_DOMAIN_METADATA_INVALID",
        ));
    }
    let field = |k: &str| {
        map.get(k)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                FederationNodeError::new(
                    "FEDERATION_REPLICA_ATTESTATION_FAILURE_DOMAIN_METADATA_INVALID",
                )
            })
    };
    let meta = FailureDomainMetadata {
        jurisdiction: field("jurisdiction")?,
        provider: field("provider")?,
        region: field("region")?,
        site_class: field("siteClass")?,
    };
    let _ = failure_domain_from_metadata(&meta)?;
    Ok(meta)
}

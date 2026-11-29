//! `FederationNode`, `FederationNodeState`, config loader, and all 17 node
//! protocol operations.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use deepseek_federation::attestation::FailureDomainMetadata;
use deepseek_federation::{OnlineFleetSigner, load_online_signer, validate_fleet_identity};
use deepseek_gateway::backup_target_store::open_target_store;
use deepseek_gateway::data_routes::workspace_root as gateway_workspace_root;
use deepseek_storage::object_set::{OBJECT_SET_SCHEMA, ObjectInventoryEntry, ObjectSet};
use deepseek_storage::receipt::RECEIPT_SCHEMA_VERSION;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::custody_dr::{
    FederatedDrDrillContext, FederatedDurabilityLedger, FederationCustodyCapabilityRegistry,
    run_federated_dr_drill, verify_and_record_dr_drill_attestation,
    verify_and_record_replica_attestation,
};
use super::journal::{
    FederatedTransferJournal, ROLE_RECEIVER, ROLE_SENDER, STATE_GRANT_REQUESTED,
    STATE_GRANT_VERIFIED, STATE_REMOTE_VERIFYING, STATE_TRANSFERRING, TRANSFER_STATES,
    TransferMetadata, state_index,
};
use super::receiver::{
    FederatedReplicaReceiver, commit_federated_replica, issue_replica_attestation,
    normalize_failure_domain_metadata,
};
use super::trust::{IngressGrantExpectation, PeerTrustRegistry, SESSION_PURPOSE_REMOTE_CUSTODY};
use super::{
    FederationNodeError, NODE_CONFIG_SCHEMA, NODE_EFFECT_SCHEMA, NODE_HEALTH_SCHEMA,
    canonical_digest, canonical_json, decode_base64_strict, encode_base64, format_utc_ts,
    nonce_digest, now_utc_iso, now_utc_ts, open_sqlite, positive_u64, require_object,
    typed_sha256_str, validate_control, validate_fleet, validate_plain_digest,
    validate_typed_digest,
};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

const NODE_CONFIG_FIELDS: [&str; 17] = [
    "schema",
    "fleetId",
    "publicIdentityPath",
    "signerBundlePath",
    "peerRegistryPath",
    "transferJournalPath",
    "receiverDbPath",
    "stagingDir",
    "durabilityDbPath",
    "custodyDbPath",
    "nodeStateDbPath",
    "remoteTargetId",
    "failureDomainMetadata",
    "readiness",
    "maxIngressBytes",
    "ownerInstanceId",
    "custody",
];

const CREATE_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_node_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    fleet_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_SEQUENCES_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_node_sequences (
    namespace TEXT PRIMARY KEY,
    sequence INTEGER NOT NULL CHECK(sequence >= 1),
    updated_at TEXT NOT NULL
)";

const CREATE_EFFECTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_node_effects (
    effect_key TEXT PRIMARY KEY,
    effect_digest TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL
)";

#[derive(Debug, Clone)]
pub struct FederationNodeConfig {
    pub workspace_root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct FederationNodeState {
    db_path: PathBuf,
    identity: Value,
}

impl FederationNodeState {
    pub fn open(db_path: &Path, identity: Value) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&identity)?;
        let st = Self {
            db_path: db_path.to_path_buf(),
            identity,
        };
        st.ensure_schema()?;
        st.bind_identity()?;
        Ok(st)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn connect(&self) -> Result<Connection, FederationNodeError> {
        open_sqlite(&self.db_path, "FEDERATION_NODE_STATE_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_IDENTITY_SQL};
             {CREATE_SEQUENCES_SQL};
             {CREATE_EFFECTS_SQL};"
        ))
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
        })
    }

    fn bind_identity(&self) -> Result<(), FederationNodeError> {
        let id_json = canonical_json(&self.identity, "FEDERATION_NODE_STATE_IDENTITY_CONFLICT")?;
        let id_dig = typed_sha256_str(id_json.as_bytes());
        let fleet_id = self
            .identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_fp = self
            .identity
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bound_at = now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT fleet_id, root_fingerprint, identity_digest, identity_json
                 FROM federation_node_identity WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_node_identity (
                        singleton, fleet_id, root_fingerprint, identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                    params![fleet_id, root_fp, id_dig, id_json, bound_at],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
            }
            Some((f, rfp, dig, js)) => {
                if f != fleet_id || rfp != root_fp || dig != id_dig || js != id_json {
                    return Err(FederationNodeError::new(
                        "FEDERATION_NODE_STATE_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn next_sequence(&self, namespace: &str, now_ts: i64) -> Result<u64, FederationNodeError> {
        if namespace.trim().is_empty() {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_SEQUENCE_NAMESPACE_INVALID",
            ));
        }
        let timestamp = format_utc_ts(now_ts, "FEDERATION_NODE_TIME_INVALID")?;
        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT sequence FROM federation_node_sequences WHERE namespace = ?1",
                params![namespace],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        let next = match current {
            None => {
                tx.execute(
                    "INSERT INTO federation_node_sequences (namespace, sequence, updated_at)
                     VALUES (?1, 1, ?2)",
                    params![namespace, timestamp],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                1
            }
            Some(cur) => {
                let n = cur + 1;
                tx.execute(
                    "UPDATE federation_node_sequences SET sequence = ?1, updated_at = ?2 WHERE namespace = ?3",
                    params![n, timestamp, namespace],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                n
            }
        };
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
        })?;
        Ok(next as u64)
    }

    pub fn get_effect(&self, effect_key: &str) -> Result<Option<Value>, FederationNodeError> {
        let conn = self.connect()?;
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT effect_digest, payload_json FROM federation_node_effects WHERE effect_key = ?1",
                params![effect_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        let Some((dig, pjson)) = row else {
            return Ok(None);
        };
        let payload: Value = serde_json::from_str(&pjson)
            .map_err(|_| FederationNodeError::new("FEDERATION_NODE_EFFECT_COMMITMENT_INVALID"))?;
        if canonical_digest(&payload, "FEDERATION_NODE_EFFECT_COMMITMENT_INVALID")? != dig {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_EFFECT_COMMITMENT_INVALID",
            ));
        }
        Ok(Some(payload))
    }

    pub fn put_effect(
        &self,
        effect_key: &str,
        payload: Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        if effect_key.trim().is_empty() {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_EFFECT_KEY_INVALID",
            ));
        }
        let _ = require_object(&payload, "FEDERATION_NODE_EFFECT_INVALID")?;
        let pjson = canonical_json(&payload, "FEDERATION_NODE_EFFECT_INVALID")?;
        let pdig = typed_sha256_str(pjson.as_bytes());
        let created_at = format_utc_ts(now_ts, "FEDERATION_NODE_TIME_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT effect_digest, payload_json FROM federation_node_effects WHERE effect_key = ?1",
                params![effect_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_NODE_STATE_DB_ERROR", e.to_string())
            })?;
        match existing {
            Some((ex_dig, ex_json)) => {
                if ex_dig != pdig || ex_json != pjson {
                    return Err(FederationNodeError::new(
                        "FEDERATION_NODE_EFFECT_IDENTITY_CONFLICT",
                    ));
                }
                let val: Value = serde_json::from_str(&ex_json).map_err(|_| {
                    FederationNodeError::new("FEDERATION_NODE_EFFECT_COMMITMENT_INVALID")
                })?;
                Ok(val)
            }
            None => {
                tx.execute(
                    "INSERT INTO federation_node_effects (effect_key, effect_digest, payload_json, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![effect_key, pdig, pjson, created_at],
                )
                .map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message(
                        "FEDERATION_NODE_STATE_DB_ERROR",
                        e.to_string(),
                    )
                })?;
                Ok(payload)
            }
        }
    }
}

pub struct FederationNode {
    identity: Value,
    signer: OnlineFleetSigner,
    peer_registry: PeerTrustRegistry,
    transfer_journal: FederatedTransferJournal,
    receiver: FederatedReplicaReceiver,
    durability_ledger: FederatedDurabilityLedger,
    custody_registry: FederationCustodyCapabilityRegistry,
    state: FederationNodeState,
    remote_target_id: String,
    failure_domain_metadata: FailureDomainMetadata,
    readiness: Value,
    max_ingress_bytes: u64,
    owner_instance_id: String,
    workspace_root: PathBuf,
}

impl FederationNode {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        identity: Value,
        signer: OnlineFleetSigner,
        peer_registry: PeerTrustRegistry,
        transfer_journal: FederatedTransferJournal,
        receiver: FederatedReplicaReceiver,
        durability_ledger: FederatedDurabilityLedger,
        custody_registry: FederationCustodyCapabilityRegistry,
        state: FederationNodeState,
        remote_target_id: &str,
        failure_domain_metadata: Value,
        readiness: Value,
        max_ingress_bytes: u64,
        owner_instance_id: &str,
        workspace_root: PathBuf,
    ) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&identity)?;
        let id_canon = canonical_json(&identity, "FEDERATION_NODE_LOCAL_IDENTITY_CONFLICT")?;
        let same_ids = [
            peer_registry.local_identity(),
            transfer_journal.local_identity(),
        ]
        .iter()
        .all(|v| {
            canonical_json(v, "FEDERATION_NODE_LOCAL_IDENTITY_CONFLICT")
                .ok()
                .as_ref()
                == Some(&id_canon)
        });
        if !same_ids {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_LOCAL_IDENTITY_CONFLICT",
            ));
        }
        let fleet_id = identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if signer.fleet_id() != fleet_id {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_SIGNER_IDENTITY_CONFLICT",
            ));
        }
        let rtid = validate_control(
            Some(&Value::String(remote_target_id.to_string())),
            "FEDERATION_NODE_REMOTE_TARGET_INVALID",
        )?;
        let fd_meta = normalize_failure_domain_metadata(&failure_domain_metadata)?;
        if max_ingress_bytes == 0 || max_ingress_bytes > (i64::MAX as u64) {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_MAX_INGRESS_BYTES_INVALID",
            ));
        }
        if owner_instance_id.trim().is_empty() || owner_instance_id != owner_instance_id.trim() {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_OWNER_INSTANCE_INVALID",
            ));
        }
        Ok(Self {
            identity,
            signer,
            peer_registry,
            transfer_journal,
            receiver,
            durability_ledger,
            custody_registry,
            state,
            remote_target_id: rtid,
            failure_domain_metadata: fd_meta,
            readiness,
            max_ingress_bytes,
            owner_instance_id: owner_instance_id.to_string(),
            workspace_root,
        })
    }

    pub fn health(&self) -> Value {
        json!({
            "schema": NODE_HEALTH_SCHEMA,
            "fleetId": self.identity.get("fleetId").cloned().unwrap_or(Value::Null),
            "rootFingerprint": self.identity.get("rootFingerprint").cloned().unwrap_or(Value::Null),
            "signerKeyId": self.signer.signer_key_id(),
            "pid": std::process::id(),
            "remoteTargetId": self.remote_target_id,
            "ready": true,
        })
    }

    pub fn issue_readiness(&self) -> Result<Value, FederationNodeError> {
        let now_ts = now_utc_ts();
        let sequence = self.state.next_sequence("readiness", now_ts)?;
        self.peer_registry.issue_readiness_attestation(
            &self.signer,
            &self.readiness,
            sequence,
            now_ts,
        )
    }

    pub fn issue_challenge(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = require_object(value, "FEDERATION_NODE_CHALLENGE_REQUEST_INVALID")?;
        let keys: HashSet<&str> = map.keys().map(String::as_str).collect();
        let dest_only: HashSet<&str> = ["destinationFleetId"].into_iter().collect();
        let dest_purp: HashSet<&str> = ["destinationFleetId", "sessionPurpose"]
            .into_iter()
            .collect();
        if keys != dest_only && keys != dest_purp {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_CHALLENGE_REQUEST_INVALID",
            ));
        }
        let dest = map
            .get("destinationFleetId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_CHALLENGE_REQUEST_INVALID"))?;
        let purpose = map
            .get("sessionPurpose")
            .and_then(Value::as_str)
            .unwrap_or(SESSION_PURPOSE_REMOTE_CUSTODY);
        self.peer_registry
            .issue_challenge(&self.signer, dest, purpose, now_utc_ts())
    }

    pub fn respond_challenge(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["challenge"],
            "FEDERATION_NODE_CHALLENGE_REQUEST_INVALID",
        )?;
        self.peer_registry.respond_challenge(
            map.get("challenge").unwrap_or(&Value::Null),
            &self.signer,
            now_utc_ts(),
        )
    }

    pub fn verify_challenge(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["challenge", "response"],
            "FEDERATION_NODE_CHALLENGE_VERIFY_INVALID",
        )?;
        self.peer_registry.verify_challenge_response(
            map.get("challenge").unwrap_or(&Value::Null),
            map.get("response").unwrap_or(&Value::Null),
            now_utc_ts(),
        )
    }

    pub fn verify_readiness(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["expectedPeerFleetId", "attestation"],
            "FEDERATION_NODE_READINESS_VERIFY_INVALID",
        )?;
        let expected_peer = map
            .get("expectedPeerFleetId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_READINESS_VERIFY_INVALID"))?;
        self.peer_registry.verify_and_record_readiness_attestation(
            map.get("attestation").unwrap_or(&Value::Null),
            expected_peer,
            now_utc_ts(),
        )
    }

    pub fn propose_transfer(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["destinationFleetId", "sourceReceipt"],
            "FEDERATION_NODE_TRANSFER_PROPOSAL_INVALID",
        )?;
        let dest = map
            .get("destinationFleetId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_TRANSFER_PROPOSAL_INVALID"))?;
        let _ = self.peer_registry.require_active_peer(dest)?;
        let source_fleet = self
            .identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (receipt, obj_set_digest) = validate_source_receipt(
            map.get("sourceReceipt").unwrap_or(&Value::Null),
            Some(source_fleet),
        )?;
        let now_ts = now_utc_ts();
        let mut transfer = self.transfer_journal.propose_transfer(
            source_fleet,
            dest,
            receipt
                .get("policyId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            receipt
                .get("backupId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            &obj_set_digest,
            now_ts,
        )?;
        let tid = transfer
            .get("transferId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.state
            .put_effect(&format!("source-receipt:{tid}"), receipt.clone(), now_ts)?;
        transfer = self.advance_sender(
            transfer,
            STATE_GRANT_REQUESTED,
            &json!({
                "requestKind": SESSION_PURPOSE_REMOTE_CUSTODY,
                "transferId": tid,
            }),
            now_ts,
        )?;
        let receipt_dig = canonical_digest(&receipt, "FEDERATION_SOURCE_RECEIPT_INVALID")?;
        Ok(json!({
            "transfer": transfer,
            "sourceReceiptDigest": receipt_dig,
            "objectSetDigest": obj_set_digest,
        }))
    }

    pub fn verify_ingress_grant(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(value, &["grant"], "FEDERATION_NODE_GRANT_VERIFY_INVALID")?;
        let grant = map.get("grant").unwrap_or(&Value::Null);
        let gobj = require_object(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        let tid = validate_typed_digest(gobj.get("transferId"), "FEDERATION_TRANSFER_ID_INVALID")?;
        let transfer = self.require_transfer(&tid, Some(ROLE_SENDER))?;
        let now_ts = now_utc_ts();
        let verified = self.peer_registry.verify_ingress_grant(
            grant,
            &IngressGrantExpectation {
                source_fleet_id: transfer
                    .get("sourceFleetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                destination_fleet_id: transfer
                    .get("destinationFleetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                transfer_id: &tid,
                policy_id: transfer
                    .get("policyId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                backup_id: transfer
                    .get("backupId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                object_set_digest: transfer
                    .get("objectSetDigest")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            },
            now_ts,
        )?;
        self.state
            .put_effect(&format!("sender-grant:{tid}"), verified.clone(), now_ts)?;
        let _ = self.advance_sender(
            transfer.clone(),
            STATE_GRANT_VERIFIED,
            &json!({
                "grantIds": [verified.get("grantId").cloned().unwrap_or(Value::Null)],
                "objectSetDigest": transfer.get("objectSetDigest").cloned().unwrap_or(Value::Null),
            }),
            now_ts,
        )?;
        Ok(verified)
    }

    pub fn mark_remote_verifying(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let transfer = self.require_transfer(transfer_id, Some(ROLE_SENDER))?;
        let map = super::exact_object(
            value,
            &["grantId", "remoteTargetId"],
            "FEDERATION_NODE_REMOTE_VERIFYING_INVALID",
        )?;
        let req_gid = map
            .get("grantId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let stored_grant = self
            .state
            .get_effect(&format!("sender-grant:{transfer_id}"))?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_NOT_FOUND"))?;
        if stored_grant.get("grantId").and_then(Value::as_str) != Some(req_gid) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_NOT_FOUND",
            ));
        }
        let receipt = self
            .state
            .get_effect(&format!("source-receipt:{transfer_id}"))?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_NOT_FOUND"))?;
        let raw_objects = receipt
            .get("objects")
            .and_then(Value::as_array)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
        let objects: Vec<ObjectInventoryEntry> =
            serde_json::from_value(Value::Array(raw_objects.clone()))
                .map_err(|_| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
        let total_bytes: u64 = objects.iter().map(|o| o.size).sum();
        let target_id = validate_control(
            map.get("remoteTargetId"),
            "FEDERATION_REPLICA_ATTESTATION_REMOTE_TARGET_INVALID",
        )?;
        let now_ts = now_utc_ts();
        let updated = self.advance_sender(
            transfer,
            STATE_TRANSFERRING,
            &json!({
                "componentCount": objects.len(),
                "ciphertextBytes": total_bytes,
            }),
            now_ts,
        )?;
        self.advance_sender(
            updated,
            STATE_REMOTE_VERIFYING,
            &json!({
                "targetId": target_id,
                "storageProtocol": OBJECT_SET_SCHEMA,
            }),
            now_ts,
        )
    }

    pub fn issue_ingress_grant(&self, value: &Value) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &[
                "sourceFleetId",
                "sessionNonce",
                "transferId",
                "policyId",
                "backupId",
                "objectSetDigest",
                "totalBytes",
            ],
            "FEDERATION_NODE_GRANT_REQUEST_INVALID",
        )?;
        let total_bytes = positive_u64(
            map.get("totalBytes"),
            "FEDERATION_INGRESS_MAX_BYTES_INVALID",
        )?;
        if total_bytes > self.max_ingress_bytes {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_MAX_BYTES_EXCEEDED",
            ));
        }
        let source_fleet = map
            .get("sourceFleetId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let session_nonce = map
            .get("sessionNonce")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let tid = map
            .get("transferId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let pid = map
            .get("policyId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let bid = map
            .get("backupId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let odig = map
            .get("objectSetDigest")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_GRANT_REQUEST_INVALID"))?;
        let dest_fleet = self
            .identity
            .get("fleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expected_prefix = format!("federation/{source_fleet}/{tid}/");
        let now_ts = now_utc_ts();

        let _ = self.peer_registry.require_active_peer(source_fleet)?;
        let _ = self.transfer_journal.accept_or_resume_transfer(
            &TransferMetadata {
                transfer_id: tid,
                source_fleet_id: source_fleet,
                destination_fleet_id: dest_fleet,
                policy_id: pid,
                backup_id: bid,
                object_set_digest: odig,
            },
            now_ts,
        )?;
        let sdig = nonce_digest(session_nonce, "FEDERATION_CHALLENGE_NONCE_INVALID")?;
        if let Some(existing) = self
            .peer_registry
            .get_ingress_grant_by_session_nonce(&sdig)?
        {
            let grant = existing
                .get("grant")
                .filter(|v| v.is_object())
                .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_SESSION_REPLAY"))?;
            for (field, expected) in [
                ("sourceFleetId", Value::String(source_fleet.to_string())),
                ("destinationFleetId", Value::String(dest_fleet.to_string())),
                ("transferId", Value::String(tid.to_string())),
                ("policyId", Value::String(pid.to_string())),
                ("backupId", Value::String(bid.to_string())),
                ("objectSetDigest", Value::String(odig.to_string())),
                (
                    "allowedObjectPrefix",
                    Value::String(expected_prefix.clone()),
                ),
                ("maxBytes", json!(total_bytes)),
            ] {
                if existing.get(field) != Some(&expected) || grant.get(field) != Some(&expected) {
                    return Err(FederationNodeError::new(
                        "FEDERATION_INGRESS_SESSION_REPLAY",
                    ));
                }
            }
            return Ok(grant.clone());
        }
        self.peer_registry.issue_ingress_grant(
            &self.signer,
            source_fleet,
            session_nonce,
            tid,
            pid,
            bid,
            odig,
            &expected_prefix,
            total_bytes,
            now_ts,
        )
    }

    pub fn declare_replica(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["grantId", "sourceReceipt"],
            "FEDERATION_NODE_REPLICA_DECLARATION_INVALID",
        )?;
        let grant_id = map.get("grantId").and_then(Value::as_str).ok_or_else(|| {
            FederationNodeError::new("FEDERATION_NODE_REPLICA_DECLARATION_INVALID")
        })?;
        let grant = self.grant_for_transfer(transfer_id, grant_id, true)?;
        self.receiver.declare_object_set(
            &grant,
            transfer_id,
            map.get("sourceReceipt").unwrap_or(&Value::Null),
            now_utc_ts(),
        )
    }

    pub fn expected_component_size(
        &self,
        transfer_id: &str,
        component_digest: &str,
        grant_id: &str,
    ) -> Result<u64, FederationNodeError> {
        let _ = self.grant_for_transfer(transfer_id, grant_id, true)?;
        let digest = validate_plain_digest(
            Some(&Value::String(component_digest.to_string())),
            "FEDERATION_REPLICA_COMPONENT_DIGEST_INVALID",
        )?;
        let matched = self
            .receiver
            .list_components(transfer_id)?
            .into_iter()
            .find(|c| c.get("ciphertextDigest").and_then(Value::as_str) == Some(digest.as_str()))
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_NOT_DECLARED"))?;
        matched
            .get("ciphertextSize")
            .and_then(Value::as_u64)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_COMPONENT_SIZE_INVALID"))
    }

    pub fn receive_component_reader<R: Read>(
        &self,
        transfer_id: &str,
        component_digest: &str,
        grant_id: &str,
        write_id: &str,
        reader: R,
    ) -> Result<Value, FederationNodeError> {
        let grant = self.grant_for_transfer(transfer_id, grant_id, true)?;
        self.receiver.receive_component_reader(
            &grant,
            transfer_id,
            component_digest,
            write_id,
            reader,
            now_utc_ts(),
        )
    }

    pub fn reconcile_transfer(
        &self,
        transfer_id: &str,
        grant_id: &str,
    ) -> Result<Value, FederationNodeError> {
        let grant = self.grant_for_transfer(transfer_id, grant_id, false)?;
        let mut res = self.transfer_journal.reconcile_transfer(
            &TransferMetadata {
                transfer_id,
                source_fleet_id: grant
                    .get("sourceFleetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                destination_fleet_id: grant
                    .get("destinationFleetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                policy_id: grant
                    .get("policyId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                backup_id: grant
                    .get("backupId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                object_set_digest: grant
                    .get("objectSetDigest")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            },
            now_utc_ts(),
        )?;
        let committed = self
            .state
            .get_effect(&format!("replica-commit:{transfer_id}"))?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert(
                "committedEffect".to_string(),
                committed.unwrap_or(Value::Null),
            );
        }
        Ok(res)
    }

    pub fn commit_replica(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["grantId"],
            "FEDERATION_NODE_COMMIT_REQUEST_INVALID",
        )?;
        let grant_id = map
            .get("grantId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_COMMIT_REQUEST_INVALID"))?;
        let _ = self.grant_for_transfer(transfer_id, grant_id, true)?;
        let effect_key = format!("replica-commit:{transfer_id}");
        if let Some(existing) = self.state.get_effect(&effect_key)? {
            return Ok(existing);
        }
        let now_ts = now_utc_ts();
        let committed = commit_federated_replica(
            &self.receiver,
            transfer_id,
            &self.remote_target_id,
            &self.owner_instance_id,
            now_ts,
            &self.workspace_root,
        )?;
        let seq = self
            .state
            .next_sequence(&format!("replica:{transfer_id}"), now_ts)?;
        let attestation = issue_replica_attestation(
            &self.signer,
            &self.peer_registry,
            &self.transfer_journal,
            &committed,
            &self.failure_domain_metadata,
            seq,
            now_ts,
        )?;
        let effect = json!({
            "schema": NODE_EFFECT_SCHEMA,
            "effectType": "FEDERATED_REPLICA_COMMIT",
            "transferId": transfer_id,
            "targetId": committed.target_id,
            "receipt": committed.receipt,
            "commit": committed.commit,
            "remoteReceiptBase64": encode_base64(&committed.receipt_bytes),
            "remoteCommitBase64": encode_base64(&committed.commit_bytes),
            "attestation": attestation,
            "fencingToken": committed.fencing_token,
            "converged": committed.converged,
            "reconciled": committed.reconciled,
        });
        self.state.put_effect(&effect_key, effect, now_ts)
    }

    pub fn verify_replica_attestation(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(
            value,
            &["attestation", "remoteReceiptBase64", "remoteCommitBase64"],
            "FEDERATION_NODE_REPLICA_VERIFY_INVALID",
        )?;
        let _ = self.require_transfer(transfer_id, Some(ROLE_SENDER))?;
        let receipt = self
            .state
            .get_effect(&format!("source-receipt:{transfer_id}"))?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_NOT_FOUND"))?;
        let rbytes = decode_base64_strict(
            map.get("remoteReceiptBase64"),
            "FEDERATION_REPLICA_REMOTE_RECEIPT_ENCODING_INVALID",
        )?;
        let cbytes = decode_base64_strict(
            map.get("remoteCommitBase64"),
            "FEDERATION_REPLICA_REMOTE_COMMIT_ENCODING_INVALID",
        )?;
        let now_ts = now_utc_ts();
        let accepted = verify_and_record_replica_attestation(
            map.get("attestation").unwrap_or(&Value::Null),
            &self.peer_registry,
            &self.transfer_journal,
            &receipt,
            &rbytes,
            &cbytes,
            now_ts,
        )?;
        let copy_record = self.durability_ledger.record_verified_copy(
            &self.peer_registry,
            &self.transfer_journal,
            transfer_id,
            now_ts,
        )?;
        let completed = self.require_transfer(transfer_id, Some(ROLE_SENDER))?;
        Ok(json!({
            "attestation": accepted,
            "federatedCopy": copy_record,
            "transfer": completed,
        }))
    }

    pub fn run_dr_drill(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let map = super::exact_object(value, &["requestId"], "FEDERATION_NODE_DR_REQUEST_INVALID")?;
        let request_id =
            validate_control(map.get("requestId"), "FEDERATION_NODE_DR_REQUEST_INVALID")?;
        let effect_key = format!("dr-drill:{request_id}");
        if let Some(existing) = self.state.get_effect(&effect_key)? {
            if existing.get("transferId").and_then(Value::as_str) != Some(transfer_id) {
                return Err(FederationNodeError::new(
                    "FEDERATION_NODE_EFFECT_IDENTITY_CONFLICT",
                ));
            }
            return Ok(existing);
        }
        let replica = self
            .state
            .get_effect(&format!("replica-commit:{transfer_id}"))?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_REMOTE_COMMIT_MISSING"))?;
        let now_ts = now_utc_ts();
        let seq = self
            .state
            .next_sequence(&format!("dr:{transfer_id}"), now_ts)?;
        let (attestation, prod_result) = run_federated_dr_drill(
            &self.signer,
            &self.receiver,
            &self.peer_registry,
            &self.custody_registry,
            &FederatedDrDrillContext {
                replica_attestation: replica.get("attestation").unwrap_or(&Value::Null),
                transfer_id,
                remote_target_id: &self.remote_target_id,
                sequence: seq,
                workspace_root: &self.workspace_root,
            },
        )?;
        let effect = json!({
            "schema": NODE_EFFECT_SCHEMA,
            "effectType": "FEDERATED_DR_DRILL",
            "requestId": request_id,
            "transferId": transfer_id,
            "attestation": attestation,
            "productionRestoreResult": prod_result,
        });
        self.state.put_effect(&effect_key, effect, now_utc_ts())
    }

    pub fn verify_dr_attestation(
        &self,
        transfer_id: &str,
        value: &Value,
    ) -> Result<Value, FederationNodeError> {
        let map =
            super::exact_object(value, &["attestation"], "FEDERATION_NODE_DR_VERIFY_INVALID")?;
        let att = map.get("attestation").unwrap_or(&Value::Null);
        let aobj = require_object(att, "FEDERATED_DR_ATTESTATION_INVALID")?;
        if aobj.get("transferId").and_then(Value::as_str) != Some(transfer_id) {
            return Err(FederationNodeError::new(
                "FEDERATED_DR_TRANSFER_ID_MISMATCH",
            ));
        }
        let accepted = verify_and_record_dr_drill_attestation(
            att,
            &self.peer_registry,
            &self.transfer_journal,
            now_utc_ts(),
        )?;
        let transfer = self.require_transfer(transfer_id, None)?;
        Ok(json!({
            "attestation": accepted,
            "transfer": transfer,
        }))
    }

    fn require_transfer(
        &self,
        transfer_id: &str,
        expected_role: Option<&str>,
    ) -> Result<Value, FederationNodeError> {
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_TRANSFER_ID_INVALID",
        )?;
        let transfer = self
            .transfer_journal
            .get_transfer(&tid)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_NOT_FOUND"))?;
        if let Some(role) = expected_role {
            if transfer.get("role").and_then(Value::as_str) != Some(role) {
                return Err(FederationNodeError::new(
                    "FEDERATION_TRANSFER_ROLE_MISMATCH",
                ));
            }
        }
        Ok(transfer)
    }

    fn grant_for_transfer(
        &self,
        transfer_id: &str,
        grant_id: &str,
        require_active: bool,
    ) -> Result<Value, FederationNodeError> {
        let transfer = self.require_transfer(transfer_id, Some(ROLE_RECEIVER))?;
        let record = self
            .peer_registry
            .get_ingress_grant(grant_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_NOT_FOUND"))?;
        if require_active {
            let source = transfer
                .get("sourceFleetId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let _ = self.peer_registry.require_active_peer(source)?;
        }
        for field in [
            "transferId",
            "sourceFleetId",
            "destinationFleetId",
            "policyId",
            "backupId",
            "objectSetDigest",
        ] {
            if record.get(field) != transfer.get(field) {
                return Err(FederationNodeError::new(
                    "FEDERATION_INGRESS_GRANT_BINDING_MISMATCH",
                ));
            }
        }
        let grant = record
            .get("grant")
            .filter(|v| v.is_object())
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_INGRESS_GRANT_IDENTITY_CONFLICT")
            })?;
        for field in [
            "transferId",
            "sourceFleetId",
            "destinationFleetId",
            "policyId",
            "backupId",
            "objectSetDigest",
        ] {
            if grant.get(field) != transfer.get(field) {
                return Err(FederationNodeError::new(
                    "FEDERATION_INGRESS_GRANT_IDENTITY_CONFLICT",
                ));
            }
        }
        Ok(grant.clone())
    }

    fn advance_sender(
        &self,
        transfer: Value,
        next_state: &str,
        details: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let cur = transfer
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let cur_idx = state_index(cur).unwrap_or(0);
        let next_idx = state_index(next_state)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_TRANSFER_STATE_INVALID"))?;
        if cur_idx > next_idx || cur_idx >= TRANSFER_STATES.len() {
            return Ok(transfer);
        }
        let rev = transfer
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        self.transfer_journal.advance_transfer(
            transfer
                .get("transferId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            rev,
            next_state,
            details,
            now_ts,
        )
    }
}

pub fn load_federation_node(
    config_path: &Path,
    signer_passphrase: &[u8],
    recovery_age_identity: Option<&Zeroizing<Vec<u8>>>,
) -> Result<FederationNode, FederationNodeError> {
    let resolved = fs::canonicalize(config_path)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_CONFIG_INVALID"))?;
    let meta = fs::metadata(&resolved)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_CONFIG_INVALID"))?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(FederationNodeError::new("FEDERATION_NODE_CONFIG_INVALID"));
    }
    let raw = fs::read_to_string(&resolved)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_CONFIG_INVALID"))?;
    let cfg: Value = serde_json::from_str(&raw)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_CONFIG_INVALID"))?;
    let cmap = cfg
        .as_object()
        .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_CONFIG_FIELDS_INVALID"))?;
    let keys: HashSet<&str> = cmap.keys().map(String::as_str).collect();
    let expected: HashSet<&str> = NODE_CONFIG_FIELDS.into_iter().collect();
    if keys != expected {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_CONFIG_FIELDS_INVALID",
        ));
    }
    if cmap.get("schema").and_then(Value::as_str) != Some(NODE_CONFIG_SCHEMA) {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_CONFIG_SCHEMA_INVALID",
        ));
    }
    let base = resolved.parent().unwrap_or_else(|| Path::new("."));
    let resolve_cfg_path = |field: &str| -> Result<PathBuf, FederationNodeError> {
        let raw_s = cmap
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FederationNodeError::with_message("FEDERATION_NODE_CONFIG_PATH_INVALID", field)
            })?;
        let candidate = PathBuf::from(raw_s);
        Ok(if candidate.is_absolute() {
            candidate
        } else {
            base.join(candidate)
        })
    };

    let public_identity_path = resolve_cfg_path("publicIdentityPath")?;
    let signer_bundle_path = resolve_cfg_path("signerBundlePath")?;
    let peer_registry_path = resolve_cfg_path("peerRegistryPath")?;
    let transfer_journal_path = resolve_cfg_path("transferJournalPath")?;
    let receiver_db_path = resolve_cfg_path("receiverDbPath")?;
    let staging_dir = resolve_cfg_path("stagingDir")?;
    let durability_db_path = resolve_cfg_path("durabilityDbPath")?;
    let custody_db_path = resolve_cfg_path("custodyDbPath")?;
    let node_state_db_path = resolve_cfg_path("nodeStateDbPath")?;

    let mutable_paths = [
        &peer_registry_path,
        &transfer_journal_path,
        &receiver_db_path,
        &staging_dir,
        &durability_db_path,
        &custody_db_path,
        &node_state_db_path,
    ];
    let uniq: HashSet<&PathBuf> = mutable_paths.iter().copied().collect();
    if uniq.len() != mutable_paths.len() {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_CONFIG_PATH_CONFLICT",
        ));
    }

    let id_raw = fs::read_to_string(&public_identity_path)
        .map_err(|_| FederationNodeError::new("FEDERATION_ROOT_IDENTITY_INVALID"))?;
    let identity: Value = serde_json::from_str(&id_raw)
        .map_err(|_| FederationNodeError::new("FEDERATION_ROOT_IDENTITY_INVALID"))?;
    validate_fleet_identity(&identity)?;
    if identity.get("fleetId") != cmap.get("fleetId") {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_CONFIG_FLEET_MISMATCH",
        ));
    }

    let now_ts = now_utc_ts();
    let now_iso = format_utc_ts(now_ts, "FEDERATION_NODE_TIME_INVALID")?;
    let bundle_raw = fs::read_to_string(&signer_bundle_path)
        .map_err(|_| FederationNodeError::new("FEDERATION_SIGNER_BUNDLE_SCHEMA_INVALID"))?;
    let bundle: Value = serde_json::from_str(&bundle_raw)
        .map_err(|_| FederationNodeError::new("FEDERATION_SIGNER_BUNDLE_SCHEMA_INVALID"))?;
    let signer = load_online_signer(&bundle, signer_passphrase, &identity, &now_iso)?;

    let rtid = cmap
        .get("remoteTargetId")
        .and_then(Value::as_str)
        .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_REMOTE_TARGET_INVALID"))?;
    let target = open_target_store(rtid, false)
        .map_err(|_| FederationNodeError::new("FEDERATION_REPLICA_TARGET_UNAVAILABLE"))?;
    if target.kind() != "s3" || target.target_id() != rtid {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_PROVIDER_TARGET_REQUIRED",
        ));
    }

    let peer_registry = PeerTrustRegistry::open(&peer_registry_path, identity.clone())?;
    let transfer_journal =
        FederatedTransferJournal::open(&transfer_journal_path, identity.clone())?;
    let receiver = FederatedReplicaReceiver::open(
        &receiver_db_path,
        &staging_dir,
        transfer_journal.clone(),
        peer_registry.clone(),
    )?;
    let durability_ledger = FederatedDurabilityLedger::open(&durability_db_path, identity.clone())?;
    let custody_registry =
        FederationCustodyCapabilityRegistry::open(&custody_db_path, identity.clone())?;
    let state = FederationNodeState::open(&node_state_db_path, identity.clone())?;

    let fleet_id = identity
        .get("fleetId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let _ = custody_registry.configure_peer_from_node(
        &peer_registry,
        fleet_id,
        cmap.get("custody").unwrap_or(&Value::Null),
        recovery_age_identity,
        now_ts,
    )?;

    let max_ingress = positive_u64(
        cmap.get("maxIngressBytes"),
        "FEDERATION_NODE_MAX_INGRESS_BYTES_INVALID",
    )?;
    let owner_instance_id = cmap
        .get("ownerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ws_root = gateway_workspace_root();

    FederationNode::new(
        identity,
        signer,
        peer_registry,
        transfer_journal,
        receiver,
        durability_ledger,
        custody_registry,
        state,
        rtid,
        cmap.get("failureDomainMetadata")
            .cloned()
            .unwrap_or(Value::Null),
        cmap.get("readiness").cloned().unwrap_or(Value::Null),
        max_ingress,
        owner_instance_id,
        ws_root,
    )
}

fn validate_source_receipt(
    value: &Value,
    expected_source_fleet_id: Option<&str>,
) -> Result<(Value, String), FederationNodeError> {
    let map = require_object(value, "FEDERATION_SOURCE_RECEIPT_INVALID")?;
    let ver = map.get("schemaVersion");
    if ver.is_none_or(|v| v.is_boolean() || v.as_u64() != Some(u64::from(RECEIPT_SCHEMA_VERSION))) {
        return Err(FederationNodeError::new(
            "FEDERATION_SOURCE_RECEIPT_INVALID",
        ));
    }
    if map.get("storageProtocol").and_then(Value::as_str) != Some(OBJECT_SET_SCHEMA) {
        return Err(FederationNodeError::new(
            "FEDERATION_SOURCE_RECEIPT_INVALID",
        ));
    }
    if map.get("creationVerified").and_then(Value::as_bool) != Some(true) {
        return Err(FederationNodeError::new(
            "FEDERATION_SOURCE_RECEIPT_INVALID",
        ));
    }
    let _ = validate_control(map.get("policyId"), "FEDERATION_TRANSFER_POLICY_ID_INVALID")?;
    let _ = validate_control(map.get("backupId"), "FEDERATION_TRANSFER_BACKUP_ID_INVALID")?;
    let raw_objects = map
        .get("objects")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
    let objects: Vec<ObjectInventoryEntry> =
        serde_json::from_value(Value::Array(raw_objects.clone()))
            .map_err(|_| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
    let obj_set = ObjectSet::try_new(objects)
        .map_err(|_| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
    let total = obj_set
        .total_size()
        .map_err(|_| FederationNodeError::new("FEDERATION_SOURCE_RECEIPT_INVALID"))?;
    let size = positive_u64(map.get("size"), "FEDERATION_SOURCE_RECEIPT_INVALID")?;
    if size != total {
        return Err(FederationNodeError::new(
            "FEDERATION_SOURCE_RECEIPT_INVALID",
        ));
    }
    let storage_dig = validate_plain_digest(
        map.get("objectSetDigest"),
        "FEDERATION_SOURCE_RECEIPT_INVALID",
    )?;
    if obj_set.compute_digest() != storage_dig {
        return Err(FederationNodeError::new(
            "FEDERATION_SOURCE_RECEIPT_INVALID",
        ));
    }
    if let (Some(expected), Some(declared)) = (
        expected_source_fleet_id,
        map.get("fleetId").and_then(Value::as_str),
    ) {
        if declared != expected {
            return Err(FederationNodeError::new(
                "FEDERATION_SOURCE_RECEIPT_FLEET_MISMATCH",
            ));
        }
    }
    Ok((value.clone(), format!("sha256:{storage_dig}")))
}

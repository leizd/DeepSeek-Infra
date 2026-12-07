//! Peer trust registry (`federation_peer_trust.sqlite3`), bilateral signed
//! challenge sessions, signed readiness attestations, and short-lived receiver
//! ingress grants.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use deepseek_federation::attestation::derive_transfer_id;
use deepseek_federation::canonical::{canonical_bytes, sha256_hex};
use deepseek_federation::{
    OnlineFleetSigner, PURPOSE_DR_ATTESTATION, PURPOSE_INGRESS_GRANT,
    PURPOSE_READINESS_ATTESTATION, PURPOSE_REPLICA_ATTESTATION, PURPOSE_SESSION_AUTHENTICATION,
    sign_federation_document, validate_fleet_identity, validate_online_signer_certificate,
    verify_federation_document,
};
use deepseek_gateway::resilience_federation_routes::build_federation_snapshot;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use super::{
    FederationNodeError, canonical_digest, canonical_json, check_secret_free, format_utc_ts,
    nonce_digest, open_sqlite, parse_utc_ts, positive_u64, random_hex_32, random_nonce_urlsafe_32,
    require_object, validate_audit_text, validate_control, validate_fleet, validate_signer_key_id,
    validate_typed_digest,
};

pub struct IngressGrantExpectation<'a> {
    pub source_fleet_id: &'a str,
    pub destination_fleet_id: &'a str,
    pub transfer_id: &'a str,
    pub policy_id: &'a str,
    pub backup_id: &'a str,
    pub object_set_digest: &'a str,
}

pub const PEER_TRUST_RECORD_SCHEMA: &str = "federation-peer-trust-record-v1";
pub const ONLINE_SIGNER_TRUST_RECORD_SCHEMA: &str = "federation-online-signer-trust-record-v1";
pub const READINESS_SEQUENCE_RECORD_SCHEMA: &str = "federation-readiness-sequence-v1";
pub const REPLICA_ATTESTATION_RECORD_SCHEMA: &str = "federated-replica-attestation-record-v1";
pub const DR_ATTESTATION_RECORD_SCHEMA: &str = "federated-dr-drill-attestation-record-v1";
pub const CHALLENGE_JOURNAL_RECORD_SCHEMA: &str = "federation-challenge-journal-v1";
pub const INGRESS_GRANT_RECORD_SCHEMA: &str = "federation-ingress-grant-record-v1";
pub const INGRESS_WRITE_RESERVATION_SCHEMA: &str = "federation-ingress-write-reservation-v1";

pub const CHALLENGE_SCHEMA: &str = "federation-challenge-v1";
pub const CHALLENGE_RESPONSE_SCHEMA: &str = "federation-challenge-response-v1";
pub const FEDERATION_SESSION_SCHEMA: &str = "federation-session-v1";
pub const READINESS_ATTESTATION_SCHEMA: &str = "federation-readiness-attestation-v1";
pub const INGRESS_GRANT_SCHEMA: &str = "federation-ingress-grant-v1";
pub const REPLICA_ATTESTATION_SCHEMA: &str = "federated-replica-attestation-v1";
pub const DR_DRILL_ATTESTATION_SCHEMA: &str = "federated-dr-drill-attestation-v1";

pub const STATE_PENDING: &str = "PENDING";
pub const STATE_VERIFIED: &str = "VERIFIED";
pub const STATE_ACTIVE: &str = "ACTIVE";
pub const STATE_SUSPENDED: &str = "SUSPENDED";
pub const STATE_REVOKED: &str = "REVOKED";

pub const CHALLENGE_DIRECTION_OUTBOUND: &str = "OUTBOUND";
pub const CHALLENGE_DIRECTION_INBOUND: &str = "INBOUND";
pub const CHALLENGE_STATE_PENDING: &str = "PENDING";
pub const CHALLENGE_STATE_RESPONDED: &str = "RESPONDED";
pub const CHALLENGE_STATE_CONSUMED: &str = "CONSUMED";

pub const SESSION_PURPOSE_REMOTE_CUSTODY: &str = "REMOTE_CUSTODY";
pub const SESSION_PURPOSE_FEDERATED_DR: &str = "FEDERATED_DR";
pub const SESSION_PURPOSE_READINESS_EXCHANGE: &str = "READINESS_EXCHANGE";

pub const INGRESS_GRANT_STATE_ACTIVE: &str = "ACTIVE";
pub const INGRESS_GRANT_STATE_REVOKED: &str = "REVOKED";

pub const MAX_CHALLENGE_LIFETIME_SECONDS: i64 = 120;
pub const MAX_READINESS_ATTESTATION_LIFETIME_SECONDS: i64 = 300;
pub const DEFAULT_INGRESS_GRANT_LIFETIME_SECONDS: i64 = 60;
pub const MAX_INGRESS_GRANT_LIFETIME_SECONDS: i64 = 300;
pub const MAX_REPLICA_ATTESTATION_BYTES: usize = 256 * 1024;
pub const MAX_DR_ATTESTATION_BYTES: usize = 256 * 1024;
pub const MAX_ATTESTATION_FUTURE_SKEW_SECONDS: i64 = 30;
pub const MAX_READINESS_SNAPSHOT_AGE_SECONDS: i64 = 300;

const CREATE_LOCAL_IDENTITY_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_local_identity (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    fleet_id TEXT NOT NULL,
    root_key_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    bound_at TEXT NOT NULL
)";

const CREATE_PEERS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_peer_trust (
    peer_fleet_id TEXT PRIMARY KEY,
    root_key_id TEXT NOT NULL,
    root_fingerprint TEXT NOT NULL UNIQUE,
    identity_digest TEXT NOT NULL,
    identity_json TEXT NOT NULL,
    metadata_digest TEXT NOT NULL,
    metadata_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('PENDING', 'VERIFIED', 'ACTIVE', 'SUSPENDED', 'REVOKED')),
    pinned_by TEXT NOT NULL,
    state_reason TEXT NOT NULL,
    pinned_at TEXT NOT NULL,
    verified_at TEXT,
    activated_at TEXT,
    suspended_at TEXT,
    revoked_at TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    updated_at TEXT NOT NULL
)";

const CREATE_EVENTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_peer_trust_events (
    event_sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_fleet_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    previous_state TEXT,
    next_state TEXT NOT NULL,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id)
)";

const CREATE_EVENTS_INDEX_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_federation_peer_trust_events_peer
ON federation_peer_trust_events(peer_fleet_id, event_sequence)";

const CREATE_SIGNERS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_online_signers (
    peer_fleet_id TEXT NOT NULL,
    signer_key_id TEXT NOT NULL UNIQUE,
    certificate_sequence INTEGER NOT NULL CHECK(certificate_sequence >= 1),
    certificate_digest TEXT NOT NULL,
    certificate_json TEXT NOT NULL,
    accepted_by TEXT NOT NULL,
    accepted_at TEXT NOT NULL,
    revoked_at TEXT,
    revoked_by TEXT,
    revocation_reason TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(peer_fleet_id, signer_key_id),
    UNIQUE(peer_fleet_id, certificate_sequence),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id)
)";

const CREATE_SIGNER_EVENTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_online_signer_events (
    event_sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_fleet_id TEXT NOT NULL,
    signer_key_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    FOREIGN KEY(peer_fleet_id, signer_key_id)
        REFERENCES federation_online_signers(peer_fleet_id, signer_key_id)
)";

const CREATE_SIGNER_EVENTS_INDEX_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_federation_online_signer_events_peer
ON federation_online_signer_events(peer_fleet_id, event_sequence)";

const CREATE_READINESS_SEQUENCES_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_readiness_sequences (
    peer_fleet_id TEXT PRIMARY KEY,
    high_sequence INTEGER NOT NULL CHECK(high_sequence >= 1),
    signer_key_id TEXT NOT NULL,
    attestation_digest TEXT NOT NULL,
    accepted_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id),
    FOREIGN KEY(peer_fleet_id, signer_key_id)
        REFERENCES federation_online_signers(peer_fleet_id, signer_key_id)
)";

const CREATE_REPLICA_ATTESTATIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_replica_attestations (
    peer_fleet_id TEXT NOT NULL,
    transfer_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence >= 1),
    signer_key_id TEXT NOT NULL,
    attestation_digest TEXT NOT NULL,
    attestation_json TEXT NOT NULL,
    accepted_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(peer_fleet_id, transfer_id),
    UNIQUE(peer_fleet_id, sequence),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id),
    FOREIGN KEY(peer_fleet_id, signer_key_id)
        REFERENCES federation_online_signers(peer_fleet_id, signer_key_id)
)";

const CREATE_DR_ATTESTATIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_dr_attestations (
    peer_fleet_id TEXT NOT NULL,
    restore_id TEXT NOT NULL,
    transfer_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence >= 1),
    signer_key_id TEXT NOT NULL,
    attestation_digest TEXT NOT NULL,
    attestation_json TEXT NOT NULL,
    accepted_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(peer_fleet_id, restore_id),
    UNIQUE(peer_fleet_id, sequence),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id),
    FOREIGN KEY(peer_fleet_id, signer_key_id)
        REFERENCES federation_online_signers(peer_fleet_id, signer_key_id)
)";

const CREATE_CHALLENGE_JOURNAL_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_challenge_journal (
    direction TEXT NOT NULL CHECK(direction IN ('OUTBOUND', 'INBOUND')),
    nonce_digest TEXT NOT NULL,
    peer_fleet_id TEXT NOT NULL,
    source_fleet_id TEXT NOT NULL,
    destination_fleet_id TEXT NOT NULL,
    session_purpose TEXT NOT NULL,
    challenge_digest TEXT NOT NULL,
    challenge_json TEXT NOT NULL,
    response_digest TEXT,
    response_json TEXT,
    state TEXT NOT NULL CHECK(state IN ('PENDING', 'RESPONDED', 'CONSUMED')),
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    completed_at TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(direction, nonce_digest),
    FOREIGN KEY(peer_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id)
)";

const CREATE_CHALLENGE_NONCE_INDEX_SQL: &str = "
CREATE UNIQUE INDEX IF NOT EXISTS idx_federation_challenge_nonce
ON federation_challenge_journal(nonce_digest)";

const CREATE_INGRESS_GRANTS_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_ingress_grants (
    grant_id TEXT PRIMARY KEY,
    session_nonce_digest TEXT NOT NULL UNIQUE,
    grant_nonce_digest TEXT NOT NULL UNIQUE,
    source_fleet_id TEXT NOT NULL,
    destination_fleet_id TEXT NOT NULL,
    transfer_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    backup_id TEXT NOT NULL,
    object_set_digest TEXT NOT NULL,
    allowed_object_prefix TEXT NOT NULL,
    max_bytes INTEGER NOT NULL CHECK(max_bytes > 0),
    signer_key_id TEXT NOT NULL,
    grant_digest TEXT NOT NULL,
    grant_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('ACTIVE', 'REVOKED')),
    bytes_reserved INTEGER NOT NULL CHECK(bytes_reserved >= 0),
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    FOREIGN KEY(source_fleet_id) REFERENCES federation_peer_trust(peer_fleet_id)
)";

const CREATE_INGRESS_WRITES_SQL: &str = "
CREATE TABLE IF NOT EXISTS federation_ingress_writes (
    grant_id TEXT NOT NULL,
    write_id TEXT NOT NULL,
    object_key TEXT NOT NULL,
    byte_count INTEGER NOT NULL CHECK(byte_count > 0),
    bytes_reserved_after INTEGER NOT NULL CHECK(bytes_reserved_after > 0),
    reserved_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    PRIMARY KEY(grant_id, write_id),
    FOREIGN KEY(grant_id) REFERENCES federation_ingress_grants(grant_id)
)";

const CREATE_INGRESS_OBJECT_KEY_INDEX_SQL: &str = "
CREATE UNIQUE INDEX IF NOT EXISTS idx_federation_ingress_writes_object_key
ON federation_ingress_writes(grant_id, object_key)";

#[derive(Debug, Clone)]
pub struct PeerTrustRegistry {
    db_path: PathBuf,
    local_identity: Value,
}

impl PeerTrustRegistry {
    pub fn open(db_path: &Path, local_identity: Value) -> Result<Self, FederationNodeError> {
        validate_fleet_identity(&local_identity)?;
        let reg = Self {
            db_path: db_path.to_path_buf(),
            local_identity,
        };
        reg.ensure_schema()?;
        reg.bind_local_identity()?;
        Ok(reg)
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
        open_sqlite(&self.db_path, "FEDERATION_TRUST_DB_ERROR")
    }

    fn ensure_schema(&self) -> Result<(), FederationNodeError> {
        let conn = self.connect()?;
        conn.execute_batch(&format!(
            "{CREATE_LOCAL_IDENTITY_SQL};
             {CREATE_PEERS_SQL};
             {CREATE_EVENTS_SQL};
             {CREATE_EVENTS_INDEX_SQL};
             {CREATE_SIGNERS_SQL};
             {CREATE_SIGNER_EVENTS_SQL};
             {CREATE_SIGNER_EVENTS_INDEX_SQL};
             {CREATE_READINESS_SEQUENCES_SQL};
             {CREATE_REPLICA_ATTESTATIONS_SQL};
             {CREATE_DR_ATTESTATIONS_SQL};
             {CREATE_CHALLENGE_JOURNAL_SQL};
             {CREATE_CHALLENGE_NONCE_INDEX_SQL};
             {CREATE_INGRESS_GRANTS_SQL};
             {CREATE_INGRESS_WRITES_SQL};
             {CREATE_INGRESS_OBJECT_KEY_INDEX_SQL};"
        ))
        .map_err(|e| FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string()))
    }

    fn bind_local_identity(&self) -> Result<(), FederationNodeError> {
        let identity_json = canonical_json(
            &self.local_identity,
            "FEDERATION_TRUST_CANONICAL_PAYLOAD_INVALID",
        )?;
        let identity_digest = super::typed_sha256_str(identity_json.as_bytes());
        let fleet_id = self.local_fleet_id().to_string();
        let root_key_id = self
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
        let bound_at = super::now_utc_iso()?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT fleet_id, root_key_id, root_fingerprint, identity_digest, identity_json
                 FROM federation_local_identity WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_local_identity (
                        singleton, fleet_id, root_key_id, root_fingerprint,
                        identity_digest, identity_json, bound_at
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        fleet_id,
                        root_key_id,
                        root_fp,
                        identity_digest,
                        identity_json,
                        bound_at
                    ],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
                })?;
                tx.commit().map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
                })?;
            }
            Some((f, rkid, rfp, dig, js)) => {
                if f != fleet_id
                    || rkid != root_key_id
                    || rfp != root_fp
                    || dig != identity_digest
                    || js != identity_json
                {
                    return Err(FederationNodeError::new(
                        "FEDERATION_LOCAL_IDENTITY_CONFLICT",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn pin_peer_identity(
        &self,
        peer_identity: &Value,
        pinned_metadata: &Value,
        actor: &str,
        reason: &str,
        activate: bool,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        validate_fleet_identity(peer_identity)?;
        let peer_fleet_id = validate_fleet(
            peer_identity.get("fleetId"),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        if peer_fleet_id == self.local_fleet_id() {
            return Err(FederationNodeError::new(
                "FEDERATION_PEER_REFLECTION_REJECTED",
            ));
        }
        let metadata = validate_peer_metadata(pinned_metadata)?;
        let norm_actor = validate_audit_text(
            Some(&Value::String(actor.to_string())),
            "FEDERATION_TRUST_ACTOR_INVALID",
        )?;
        let norm_reason = validate_audit_text(
            Some(&Value::String(reason.to_string())),
            "FEDERATION_TRUST_REASON_INVALID",
        )?;
        let timestamp = format_utc_ts(now_ts, "FEDERATION_TRUST_TIMESTAMP_INVALID")?;
        let identity_json =
            canonical_json(peer_identity, "FEDERATION_TRUST_CANONICAL_PAYLOAD_INVALID")?;
        let identity_digest = super::typed_sha256_str(identity_json.as_bytes());
        let metadata_json =
            canonical_json(&metadata, "FEDERATION_TRUST_CANONICAL_PAYLOAD_INVALID")?;
        let metadata_digest = super::typed_sha256_str(metadata_json.as_bytes());
        let root_key_id = peer_identity
            .get("rootKeyId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let root_fingerprint = peer_identity
            .get("rootFingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let state = if activate {
            STATE_ACTIVE
        } else {
            STATE_PENDING
        };
        let verified_at = if activate {
            Some(timestamp.clone())
        } else {
            None
        };
        let activated_at = if activate {
            Some(timestamp.clone())
        } else {
            None
        };

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String, String)> = tx
            .query_row(
                "SELECT root_fingerprint, identity_digest, state FROM federation_peer_trust WHERE peer_fleet_id = ?1",
                params![peer_fleet_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((ex_fp, ex_dig, _)) = existing {
            if ex_fp != root_fingerprint || ex_dig != identity_digest {
                return Err(FederationNodeError::new(
                    "FEDERATION_PEER_IDENTITY_CONFLICT",
                ));
            }
            return read_peer_record(&tx, &peer_fleet_id)?
                .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_NOT_PINNED"));
        }
        let fp_conflict: Option<String> = tx
            .query_row(
                "SELECT peer_fleet_id FROM federation_peer_trust WHERE root_fingerprint = ?1",
                params![root_fingerprint],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if fp_conflict.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_PEER_FINGERPRINT_CONFLICT",
            ));
        }

        tx.execute(
            "INSERT INTO federation_peer_trust (
                peer_fleet_id, root_key_id, root_fingerprint,
                identity_digest, identity_json, metadata_digest, metadata_json,
                state, pinned_by, state_reason, pinned_at,
                verified_at, activated_at, suspended_at, revoked_at, revision, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, NULL, 1, ?11)",
            params![
                peer_fleet_id,
                root_key_id,
                root_fingerprint,
                identity_digest,
                identity_json,
                metadata_digest,
                metadata_json,
                state,
                norm_actor,
                norm_reason,
                timestamp,
                verified_at,
                activated_at,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;

        tx.execute(
            "INSERT INTO federation_peer_trust_events (
                peer_fleet_id, event_type, previous_state, next_state, actor, reason, occurred_at
             ) VALUES (?1, 'PEER_PINNED', NULL, ?2, ?3, ?4, ?5)",
            params![peer_fleet_id, state, norm_actor, norm_reason, timestamp],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;

        let record = read_peer_record(&tx, &peer_fleet_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_NOT_PINNED"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn accept_online_signer(
        &self,
        peer_fleet_id: &str,
        certificate: &Value,
        actor: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let norm_actor = validate_audit_text(
            Some(&Value::String(actor.to_string())),
            "FEDERATION_TRUST_ACTOR_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_TRUST_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let peer_rec = require_active_peer_tx(&tx, &peer)?;
        let peer_identity = peer_rec
            .get("identity")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
        let errors = validate_online_signer_certificate(certificate, peer_identity, &now_iso, None);
        if let Some(first) = errors.first() {
            return Err(FederationNodeError::new(first.clone()));
        }
        let cert_obj = require_object(certificate, "FEDERATION_SIGNER_CERTIFICATE_INVALID")?;
        if cert_obj.get("fleetId").and_then(Value::as_str) != Some(peer.as_str()) {
            return Err(FederationNodeError::new(
                "FEDERATION_SIGNER_CERTIFICATE_FLEET_MISMATCH",
            ));
        }
        let signer_key_id = validate_signer_key_id(
            cert_obj.get("signerKeyId"),
            "FEDERATION_SIGNER_KEY_ID_INVALID",
        )?;
        let seq = positive_u64(
            cert_obj.get("sequence"),
            "FEDERATION_SIGNER_CERTIFICATE_SEQUENCE_INVALID",
        )?;
        let cert_json = canonical_json(certificate, "FEDERATION_TRUST_CANONICAL_PAYLOAD_INVALID")?;
        let cert_digest = super::typed_sha256_str(cert_json.as_bytes());

        let existing_key: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT certificate_digest, revoked_at FROM federation_online_signers WHERE signer_key_id = ?1",
                params![signer_key_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((ex_dig, ex_rev)) = existing_key {
            if ex_dig != cert_digest {
                return Err(FederationNodeError::new("FEDERATION_SIGNER_KEY_CONFLICT"));
            }
            if ex_rev.is_some() {
                return Err(FederationNodeError::new("FEDERATION_SIGNER_REVOKED"));
            }
            return read_signer_record(&tx, &peer, &signer_key_id)?
                .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_NOT_ACCEPTED"));
        }

        let max_seq: Option<i64> = tx
            .query_row(
                "SELECT MAX(certificate_sequence) FROM federation_online_signers WHERE peer_fleet_id = ?1",
                params![peer],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?
            .flatten();
        if let Some(prev_max) = max_seq {
            if (seq as i64) <= prev_max {
                return Err(FederationNodeError::new(
                    "FEDERATION_SIGNER_SEQUENCE_REPLAY",
                ));
            }
        }

        tx.execute(
            "INSERT INTO federation_online_signers (
                peer_fleet_id, signer_key_id, certificate_sequence, certificate_digest,
                certificate_json, accepted_by, accepted_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            params![
                peer,
                signer_key_id,
                seq as i64,
                cert_digest,
                cert_json,
                norm_actor,
                now_iso,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;

        tx.execute(
            "INSERT INTO federation_online_signer_events (
                peer_fleet_id, signer_key_id, event_type, actor, reason, occurred_at
             ) VALUES (?1, ?2, 'SIGNER_ACCEPTED', ?3, 'online-signer-accepted', ?4)",
            params![peer, signer_key_id, norm_actor, now_iso],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;

        let record = read_signer_record(&tx, &peer, &signer_key_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_NOT_ACCEPTED"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn revoke_online_signer(
        &self,
        peer_fleet_id: &str,
        signer_key_id: &str,
        actor: &str,
        reason: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let skey = validate_signer_key_id(
            Some(&Value::String(signer_key_id.to_string())),
            "FEDERATION_SIGNER_KEY_ID_INVALID",
        )?;
        let norm_actor = validate_audit_text(
            Some(&Value::String(actor.to_string())),
            "FEDERATION_TRUST_ACTOR_INVALID",
        )?;
        let norm_reason = validate_audit_text(
            Some(&Value::String(reason.to_string())),
            "FEDERATION_TRUST_REASON_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_TRUST_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let existing = read_signer_record(&tx, &peer, &skey)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_NOT_ACCEPTED"))?;
        if existing.get("revokedAt").is_some_and(|v| !v.is_null()) {
            return Ok(existing);
        }

        tx.execute(
            "UPDATE federation_online_signers
             SET revoked_at = ?1, revoked_by = ?2, revocation_reason = ?3, revision = revision + 1
             WHERE peer_fleet_id = ?4 AND signer_key_id = ?5",
            params![now_iso, norm_actor, norm_reason, peer, skey],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        tx.execute(
            "INSERT INTO federation_online_signer_events (
                peer_fleet_id, signer_key_id, event_type, actor, reason, occurred_at
             ) VALUES (?1, ?2, 'SIGNER_REVOKED', ?3, ?4, ?5)",
            params![peer, skey, norm_actor, norm_reason, now_iso],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;

        let record = read_signer_record(&tx, &peer, &skey)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_NOT_ACCEPTED"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn require_active_peer(&self, peer_fleet_id: &str) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let conn = self.connect()?;
        require_active_peer_tx(&conn, &peer)
    }

    pub fn get_peer(&self, peer_fleet_id: &str) -> Result<Option<Value>, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let conn = self.connect()?;
        read_peer_record(&conn, &peer)
    }

    pub fn get_online_signer(
        &self,
        peer_fleet_id: &str,
        signer_key_id: &str,
    ) -> Result<Option<Value>, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let skey = validate_signer_key_id(
            Some(&Value::String(signer_key_id.to_string())),
            "FEDERATION_SIGNER_KEY_ID_INVALID",
        )?;
        let conn = self.connect()?;
        read_signer_record(&conn, &peer, &skey)
    }

    pub fn require_active_signer(
        &self,
        peer_fleet_id: &str,
        signer_key_id: &str,
        at_ts: i64,
        required_purpose: &str,
    ) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let skey = validate_signer_key_id(
            Some(&Value::String(signer_key_id.to_string())),
            "FEDERATION_SIGNER_KEY_ID_INVALID",
        )?;
        let conn = self.connect()?;
        let _ = require_active_peer_tx(&conn, &peer)?;
        require_active_signer_in_tx(&conn, &peer, &skey, at_ts, required_purpose)
    }

    pub fn require_local_signer(
        &self,
        signer: &OnlineFleetSigner,
        at_ts: i64,
        doc_expires_ts: i64,
        required_purpose: &str,
    ) -> Result<Map<String, Value>, FederationNodeError> {
        let certificate = signer.certificate();
        let local = &self.local_identity;
        if signer.fleet_id() != self.local_fleet_id()
            || certificate.get("rootKeyId").and_then(Value::as_str)
                != local.get("rootKeyId").and_then(Value::as_str)
            || certificate.get("rootFingerprint").and_then(Value::as_str)
                != local.get("rootFingerprint").and_then(Value::as_str)
        {
            return Err(FederationNodeError::new("FEDERATION_LOCAL_SIGNER_MISMATCH"));
        }
        let at_iso = format_utc_ts(at_ts, "FEDERATION_NODE_TIME_INVALID")?;
        let cert_val = Value::Object(certificate.clone());
        let errors =
            validate_online_signer_certificate(&cert_val, local, &at_iso, Some(required_purpose));
        if let Some(first) = errors.first() {
            return Err(FederationNodeError::new(first.clone()));
        }
        let not_before = parse_utc_ts(
            certificate.get("notBefore"),
            "FEDERATION_SIGNER_CERTIFICATE_TIMESTAMP_INVALID",
        )?;
        let expires_at = parse_utc_ts(
            certificate.get("expiresAt"),
            "FEDERATION_SIGNER_CERTIFICATE_TIMESTAMP_INVALID",
        )?;
        if at_ts < not_before || doc_expires_ts > expires_at {
            return Err(FederationNodeError::new(
                "FEDERATION_DOCUMENT_SIGNER_WINDOW_INVALID",
            ));
        }
        Ok(certificate)
    }

    // --- Bilateral Signed Challenges ---------------------------------------

    pub fn issue_challenge(
        &self,
        signer: &OnlineFleetSigner,
        destination_fleet_id: &str,
        session_purpose: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        if !matches!(
            session_purpose,
            SESSION_PURPOSE_REMOTE_CUSTODY
                | SESSION_PURPOSE_FEDERATED_DR
                | SESSION_PURPOSE_READINESS_EXCHANGE
        ) {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_PURPOSE_INVALID",
            ));
        }
        let dest = validate_fleet(
            Some(&Value::String(destination_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let source = self.local_fleet_id().to_string();
        if dest == source {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_REFLECTION_REJECTED",
            ));
        }
        let expires_ts = now_ts + MAX_CHALLENGE_LIFETIME_SECONDS;
        let _ = self.require_active_peer(&dest)?;
        let cert =
            self.require_local_signer(signer, now_ts, expires_ts, PURPOSE_SESSION_AUTHENTICATION)?;
        let nonce = random_nonce_urlsafe_32()?;
        let issued_at = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;
        let expires_at = format_utc_ts(expires_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;
        let payload = json!({
            "schema": CHALLENGE_SCHEMA,
            "fleetId": source,
            "sourceFleetId": source,
            "destinationFleetId": dest,
            "nonce": nonce,
            "sessionPurpose": session_purpose,
            "signerCertificate": Value::Object(cert),
            "issuedAt": issued_at,
            "expiresAt": expires_at,
        });
        let challenge =
            sign_federation_document(signer, &payload, Some(PURPOSE_SESSION_AUTHENTICATION))?;
        self.record_outbound_challenge(&challenge, now_ts)?;
        Ok(challenge)
    }

    fn record_outbound_challenge(
        &self,
        challenge: &Value,
        now_ts: i64,
    ) -> Result<(), FederationNodeError> {
        let obj = require_object(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let dest = validate_fleet(
            obj.get("destinationFleetId"),
            "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
        )?;
        let source = validate_fleet(
            obj.get("sourceFleetId"),
            "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
        )?;
        if source != self.local_fleet_id() {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
            ));
        }
        let purpose = obj
            .get("sessionPurpose")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let issued_at = obj
            .get("issuedAt")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_WINDOW_INVALID"))?;
        let expires_at = obj
            .get("expiresAt")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_WINDOW_INVALID"))?;
        let issued_ts = parse_utc_ts(obj.get("issuedAt"), "FEDERATION_CHALLENGE_WINDOW_INVALID")?;
        let expires_ts = parse_utc_ts(obj.get("expiresAt"), "FEDERATION_CHALLENGE_WINDOW_INVALID")?;
        if expires_ts <= issued_ts || expires_ts - issued_ts > MAX_CHALLENGE_LIFETIME_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_WINDOW_INVALID",
            ));
        }
        let nonce_val = obj
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_NONCE_INVALID"))?;
        let ndig = nonce_digest(nonce_val, "FEDERATION_CHALLENGE_NONCE_INVALID")?;
        let cjson = canonical_json(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let cdig = super::typed_sha256_str(cjson.as_bytes());
        let rec_iso = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let _ = require_active_peer_tx(&tx, &dest)?;
        let seen: Option<String> = tx
            .query_row(
                "SELECT state FROM federation_challenge_journal WHERE nonce_digest = ?1",
                params![ndig],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if seen.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_NONCE_REPLAY",
            ));
        }
        tx.execute(
            "INSERT INTO federation_challenge_journal (
                direction, nonce_digest, peer_fleet_id, source_fleet_id, destination_fleet_id,
                session_purpose, challenge_digest, challenge_json, state,
                issued_at, expires_at, recorded_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1)",
            params![
                CHALLENGE_DIRECTION_OUTBOUND,
                ndig,
                dest,
                source,
                dest,
                purpose,
                cdig,
                cjson,
                CHALLENGE_STATE_PENDING,
                issued_at,
                expires_at,
                rec_iso,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(())
    }

    pub fn respond_challenge(
        &self,
        challenge: &Value,
        responder_signer: &OnlineFleetSigner,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let obj = require_object(challenge, "FEDERATION_CHALLENGE_INVALID")?;
        validate_exact_keys(
            obj,
            &[
                "schema",
                "fleetId",
                "sourceFleetId",
                "destinationFleetId",
                "nonce",
                "sessionPurpose",
                "signerCertificate",
                "issuedAt",
                "expiresAt",
                "signerKeyId",
                "signatureAlgorithm",
                "signature",
            ],
            "FEDERATION_CHALLENGE_INVALID",
        )?;
        let source = validate_fleet(
            obj.get("sourceFleetId"),
            "FEDERATION_CHALLENGE_FLEET_INVALID",
        )?;
        let dest = validate_fleet(
            obj.get("destinationFleetId"),
            "FEDERATION_CHALLENGE_FLEET_INVALID",
        )?;
        if obj.get("fleetId").and_then(Value::as_str) != Some(source.as_str()) {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_FLEET_MISMATCH",
            ));
        }
        if dest != self.local_fleet_id() {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_DESTINATION_MISMATCH",
            ));
        }
        if source == dest {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_REFLECTION_REJECTED",
            ));
        }
        let purpose = obj
            .get("sessionPurpose")
            .and_then(Value::as_str)
            .filter(|p| {
                matches!(
                    *p,
                    SESSION_PURPOSE_REMOTE_CUSTODY
                        | SESSION_PURPOSE_FEDERATED_DR
                        | SESSION_PURPOSE_READINESS_EXCHANGE
                )
            })
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_PURPOSE_INVALID"))?;
        let nonce_val = obj
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_NONCE_INVALID"))?;
        let ndig = nonce_digest(nonce_val, "FEDERATION_CHALLENGE_NONCE_INVALID")?;
        let issued_ts = parse_utc_ts(
            obj.get("issuedAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        let expires_ts = parse_utc_ts(
            obj.get("expiresAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        if expires_ts <= issued_ts || expires_ts - issued_ts > MAX_CHALLENGE_LIFETIME_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_WINDOW_INVALID",
            ));
        }
        if now_ts < issued_ts {
            return Err(FederationNodeError::new("FEDERATION_CHALLENGE_FROM_FUTURE"));
        }
        if now_ts >= expires_ts {
            return Err(FederationNodeError::new("FEDERATION_CHALLENGE_EXPIRED"));
        }
        let peer_rec = self.require_active_peer(&source)?;
        let peer_identity = peer_rec
            .get("identity")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
        let signer_key_id = validate_signer_key_id(
            obj.get("signerKeyId"),
            "FEDERATION_CHALLENGE_SIGNER_INVALID",
        )?;
        let _ = self.require_active_signer(
            &source,
            &signer_key_id,
            now_ts,
            PURPOSE_SESSION_AUTHENTICATION,
        )?;
        let cert_map = require_object(
            obj.get("signerCertificate").unwrap_or(&Value::Null),
            "FEDERATION_CHALLENGE_SIGNER_CERTIFICATE_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;
        let verified = verify_federation_document(
            challenge,
            cert_map,
            peer_identity,
            CHALLENGE_SCHEMA,
            &now_iso,
            PURPOSE_SESSION_AUTHENTICATION,
        )?;
        let challenge_digest = canonical_digest(&verified, "FEDERATION_CHALLENGE_INVALID")?;

        let local_cert = self.require_local_signer(
            responder_signer,
            now_ts,
            expires_ts,
            PURPOSE_SESSION_AUTHENTICATION,
        )?;
        let payload = json!({
            "schema": CHALLENGE_RESPONSE_SCHEMA,
            "fleetId": dest,
            "sourceFleetId": source,
            "destinationFleetId": dest,
            "nonce": nonce_val,
            "challengeDigest": challenge_digest,
            "sessionPurpose": purpose,
            "signerCertificate": Value::Object(local_cert),
            "respondedAt": now_iso,
            "expiresAt": obj.get("expiresAt").cloned().unwrap_or(Value::Null),
        });
        let response = sign_federation_document(
            responder_signer,
            &payload,
            Some(PURPOSE_SESSION_AUTHENTICATION),
        )?;
        self.record_inbound_response(&ndig, challenge, &response, now_ts)?;
        Ok(response)
    }

    fn record_inbound_response(
        &self,
        ndig: &str,
        challenge: &Value,
        response: &Value,
        now_ts: i64,
    ) -> Result<(), FederationNodeError> {
        let cobj = require_object(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let robj = require_object(response, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let source = validate_fleet(
            cobj.get("sourceFleetId"),
            "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
        )?;
        let dest = validate_fleet(
            cobj.get("destinationFleetId"),
            "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
        )?;
        if dest != self.local_fleet_id() {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_FLEET_BINDING_INVALID",
            ));
        }
        let cdig = canonical_digest(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let rdig = canonical_digest(response, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let cjson = canonical_json(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let rjson = canonical_json(response, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let rec_iso = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let _ = require_active_peer_tx(&tx, &source)?;
        let seen: Option<String> = tx
            .query_row(
                "SELECT state FROM federation_challenge_journal WHERE nonce_digest = ?1",
                params![ndig],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if seen.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_NONCE_REPLAY",
            ));
        }
        tx.execute(
            "INSERT INTO federation_challenge_journal (
                direction, nonce_digest, peer_fleet_id, source_fleet_id, destination_fleet_id,
                session_purpose, challenge_digest, challenge_json, response_digest, response_json,
                state, issued_at, expires_at, recorded_at, completed_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, 1)",
            params![
                CHALLENGE_DIRECTION_INBOUND,
                ndig,
                source,
                source,
                dest,
                cobj.get("sessionPurpose")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                cdig,
                cjson,
                rdig,
                rjson,
                CHALLENGE_STATE_RESPONDED,
                robj.get("respondedAt")
                    .and_then(Value::as_str)
                    .unwrap_or(&rec_iso),
                robj.get("expiresAt")
                    .and_then(Value::as_str)
                    .unwrap_or(&rec_iso),
                rec_iso,
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(())
    }

    pub fn verify_challenge_response(
        &self,
        challenge: &Value,
        response: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let cobj = require_object(challenge, "FEDERATION_CHALLENGE_INVALID")?;
        let robj = require_object(response, "FEDERATION_CHALLENGE_RESPONSE_INVALID")?;
        validate_exact_keys(
            robj,
            &[
                "schema",
                "fleetId",
                "sourceFleetId",
                "destinationFleetId",
                "nonce",
                "challengeDigest",
                "sessionPurpose",
                "signerCertificate",
                "respondedAt",
                "expiresAt",
                "signerKeyId",
                "signatureAlgorithm",
                "signature",
            ],
            "FEDERATION_CHALLENGE_RESPONSE_INVALID",
        )?;
        let source = validate_fleet(
            cobj.get("sourceFleetId"),
            "FEDERATION_CHALLENGE_FLEET_INVALID",
        )?;
        let dest = validate_fleet(
            cobj.get("destinationFleetId"),
            "FEDERATION_CHALLENGE_FLEET_INVALID",
        )?;
        if source != self.local_fleet_id() || source == dest {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_FLEET_MISMATCH",
            ));
        }
        let nonce_val = cobj
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_CHALLENGE_NONCE_INVALID"))?;
        if robj.get("nonce").and_then(Value::as_str) != Some(nonce_val) {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_NONCE_MISMATCH",
            ));
        }
        let ndig = nonce_digest(nonce_val, "FEDERATION_CHALLENGE_NONCE_INVALID")?;
        let expected_cdig = canonical_digest(challenge, "FEDERATION_CHALLENGE_INVALID")?;
        if robj.get("challengeDigest").and_then(Value::as_str) != Some(expected_cdig.as_str()) {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_DIGEST_MISMATCH",
            ));
        }
        let purpose = cobj
            .get("sessionPurpose")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if robj.get("sessionPurpose").and_then(Value::as_str) != Some(purpose) {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_PURPOSE_MISMATCH",
            ));
        }
        if robj.get("fleetId").and_then(Value::as_str) != Some(dest.as_str())
            || robj.get("sourceFleetId").and_then(Value::as_str) != Some(source.as_str())
            || robj.get("destinationFleetId").and_then(Value::as_str) != Some(dest.as_str())
        {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_FLEET_MISMATCH",
            ));
        }
        let issued_ts = parse_utc_ts(
            cobj.get("issuedAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        let expires_ts = parse_utc_ts(
            cobj.get("expiresAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        let resp_ts = parse_utc_ts(
            robj.get("respondedAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        let resp_exp = parse_utc_ts(
            robj.get("expiresAt"),
            "FEDERATION_CHALLENGE_TIMESTAMP_INVALID",
        )?;
        if now_ts >= expires_ts || resp_exp != expires_ts || resp_ts < issued_ts {
            return Err(FederationNodeError::new("FEDERATION_CHALLENGE_EXPIRED"));
        }
        let peer_rec = self.require_active_peer(&dest)?;
        let peer_identity = peer_rec
            .get("identity")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
        let resp_signer = validate_signer_key_id(
            robj.get("signerKeyId"),
            "FEDERATION_CHALLENGE_SIGNER_INVALID",
        )?;
        let _ = self.require_active_signer(
            &dest,
            &resp_signer,
            now_ts,
            PURPOSE_SESSION_AUTHENTICATION,
        )?;
        let resp_cert = require_object(
            robj.get("signerCertificate").unwrap_or(&Value::Null),
            "FEDERATION_CHALLENGE_SIGNER_CERTIFICATE_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;
        let _ = verify_federation_document(
            response,
            resp_cert,
            peer_identity,
            CHALLENGE_RESPONSE_SCHEMA,
            &now_iso,
            PURPOSE_SESSION_AUTHENTICATION,
        )?;
        self.consume_outbound_challenge(&ndig, challenge, response, now_ts)?;
        Ok(json!({
            "schema": FEDERATION_SESSION_SCHEMA,
            "sourceFleetId": source,
            "destinationFleetId": dest,
            "nonceDigest": ndig,
            "sessionPurpose": purpose,
            "challengeDigest": expected_cdig,
            "authenticatedAt": now_iso,
            "expiresAt": format_utc_ts(expires_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?,
            "signerKeyId": resp_signer,
        }))
    }

    fn consume_outbound_challenge(
        &self,
        ndig: &str,
        challenge: &Value,
        response: &Value,
        now_ts: i64,
    ) -> Result<(), FederationNodeError> {
        let cdig = canonical_digest(challenge, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let rdig = canonical_digest(response, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let rjson = canonical_json(response, "FEDERATION_CHALLENGE_DOCUMENT_INVALID")?;
        let completed_at = format_utc_ts(now_ts, "FEDERATION_CHALLENGE_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT state, challenge_digest FROM federation_challenge_journal
                 WHERE direction = ?1 AND nonce_digest = ?2",
                params![CHALLENGE_DIRECTION_OUTBOUND, ndig],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let Some((state, stored_cdig)) = existing else {
            return Err(FederationNodeError::new("FEDERATION_CHALLENGE_NOT_FOUND"));
        };
        if state != CHALLENGE_STATE_PENDING {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_NONCE_REPLAY",
            ));
        }
        if stored_cdig != cdig {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_DIGEST_MISMATCH",
            ));
        }
        let rows = tx
            .execute(
                "UPDATE federation_challenge_journal
                 SET state = ?1, response_digest = ?2, response_json = ?3,
                     completed_at = ?4, revision = revision + 1
                 WHERE direction = ?5 AND nonce_digest = ?6 AND state = ?7",
                params![
                    CHALLENGE_STATE_CONSUMED,
                    rdig,
                    rjson,
                    completed_at,
                    CHALLENGE_DIRECTION_OUTBOUND,
                    ndig,
                    CHALLENGE_STATE_PENDING,
                ],
            )
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if rows != 1 {
            return Err(FederationNodeError::new(
                "FEDERATION_CHALLENGE_NONCE_REPLAY",
            ));
        }
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(())
    }

    // --- Readiness Attestation ---------------------------------------------

    pub fn issue_readiness_attestation(
        &self,
        signer: &OnlineFleetSigner,
        readiness_cfg: &Value,
        sequence: u64,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let cfg = require_object(readiness_cfg, "FEDERATION_NODE_READINESS_CONFIG_INVALID")?;
        validate_exact_keys(
            cfg,
            &[
                "wireCompatibility",
                "availableFailureDomains",
                "forecastHeadroom",
                "costClass",
                "readiness",
            ],
            "FEDERATION_NODE_READINESS_CONFIG_INVALID",
        )?;
        let wires: Vec<String> = cfg
            .get("wireCompatibility")
            .and_then(Value::as_array)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID"))?
            .iter()
            .map(|v| {
                v.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let domains: Vec<String> = cfg
            .get("availableFailureDomains")
            .and_then(Value::as_array)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID"))?
            .iter()
            .map(|v| {
                v.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let headroom = match cfg.get("forecastHeadroom") {
            Some(Value::Null) => None,
            Some(v) if !v.is_boolean() => v.as_i64(),
            _ => {
                return Err(FederationNodeError::new(
                    "FEDERATION_NODE_READINESS_CONFIG_INVALID",
                ));
            }
        };
        let cost_class = cfg
            .get("costClass")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID"))?;
        let readiness = cfg
            .get("readiness")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_READINESS_CONFIG_INVALID"))?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_READINESS_TIMESTAMP_INVALID")?;
        let snapshot = build_federation_snapshot(
            self.local_fleet_id(),
            Some(&wires),
            &domains,
            headroom,
            cost_class,
            readiness,
            Some(&now_iso),
        )
        .map_err(FederationNodeError::new)?;
        let digest = snapshot
            .get("snapshotDigest")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_READINESS_SNAPSHOT_DIGEST_INVALID")
            })?;
        let expires_ts = now_ts + 120;
        let expires_iso = format_utc_ts(expires_ts, "FEDERATION_READINESS_TIMESTAMP_INVALID")?;
        let cert =
            self.require_local_signer(signer, now_ts, expires_ts, PURPOSE_READINESS_ATTESTATION)?;
        let doc = json!({
            "schema": READINESS_ATTESTATION_SCHEMA,
            "fleetId": signer.fleet_id(),
            "sequence": sequence,
            "snapshotDigest": digest,
            "snapshot": snapshot,
            "signerCertificate": Value::Object(cert),
            "signedAt": now_iso,
            "expiresAt": expires_iso,
        });
        let signed = sign_federation_document(signer, &doc, Some(PURPOSE_READINESS_ATTESTATION))?;
        Ok(signed)
    }

    pub fn verify_and_record_readiness_attestation(
        &self,
        attestation: &Value,
        expected_peer_fleet_id: &str,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let obj = require_object(attestation, "FEDERATION_READINESS_ATTESTATION_INVALID")?;
        validate_exact_keys(
            obj,
            &[
                "schema",
                "fleetId",
                "sequence",
                "snapshotDigest",
                "snapshot",
                "signerCertificate",
                "signedAt",
                "expiresAt",
                "signerKeyId",
                "signatureAlgorithm",
                "signature",
            ],
            "FEDERATION_READINESS_ATTESTATION_FIELDS_INVALID",
        )?;
        let expected_peer = validate_fleet(
            Some(&Value::String(expected_peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let fleet_id = validate_fleet(obj.get("fleetId"), "FEDERATION_PEER_FLEET_ID_INVALID")?;
        if fleet_id != expected_peer {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_FLEET_MISMATCH",
            ));
        }
        let seq = positive_u64(obj.get("sequence"), "FEDERATION_READINESS_SEQUENCE_INVALID")?;
        let signed_ts = parse_utc_ts(
            obj.get("signedAt"),
            "FEDERATION_READINESS_TIMESTAMP_INVALID",
        )?;
        let expires_ts = parse_utc_ts(
            obj.get("expiresAt"),
            "FEDERATION_READINESS_TIMESTAMP_INVALID",
        )?;
        if expires_ts <= signed_ts
            || expires_ts - signed_ts > MAX_READINESS_ATTESTATION_LIFETIME_SECONDS
        {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_ATTESTATION_LIFETIME_INVALID",
            ));
        }
        if now_ts >= expires_ts {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_ATTESTATION_EXPIRED",
            ));
        }
        if signed_ts - now_ts > MAX_ATTESTATION_FUTURE_SKEW_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_ATTESTATION_FROM_FUTURE",
            ));
        }

        let snap_obj = require_object(
            obj.get("snapshot").unwrap_or(&Value::Null),
            "FEDERATION_READINESS_SNAPSHOT_INVALID",
        )?;
        let snap_val = Value::Object(snap_obj.clone());
        check_secret_free(
            &snap_val,
            "FEDERATION_READINESS_SNAPSHOT_CONTAINS_CREDENTIALS",
        )?;
        if snap_obj.get("snapshotSchema").and_then(Value::as_str)
            != Some("federation-readiness-snapshot-v1")
        {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_SCHEMA_INVALID",
            ));
        }
        if snap_obj.get("fleetId").and_then(Value::as_str) != Some(expected_peer.as_str()) {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_FLEET_MISMATCH",
            ));
        }
        let snap_digest = snap_obj
            .get("snapshotDigest")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_READINESS_SNAPSHOT_DIGEST_INVALID")
            })?;
        if obj.get("snapshotDigest").and_then(Value::as_str) != Some(snap_digest) {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_DIGEST_INVALID",
            ));
        }
        let mut fields_for_digest = snap_obj.clone();
        fields_for_digest.shift_remove("snapshotDigest");
        let computed_snap_digest = sha256_hex(
            deepseek_policy::python_json::dumps_compact(&Value::Object(fields_for_digest))
                .as_bytes(),
        );
        if computed_snap_digest != snap_digest {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_DIGEST_INVALID",
            ));
        }
        let snap_gen_ts = parse_utc_ts(
            snap_obj.get("generatedAt"),
            "FEDERATION_READINESS_SNAPSHOT_TIMESTAMP_INVALID",
        )?;
        if now_ts - snap_gen_ts > MAX_READINESS_SNAPSHOT_AGE_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_EXPIRED",
            ));
        }
        if snap_gen_ts - now_ts > MAX_ATTESTATION_FUTURE_SKEW_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_READINESS_SNAPSHOT_FROM_FUTURE",
            ));
        }

        let peer_rec = self.require_active_peer(&expected_peer)?;
        let peer_identity = peer_rec
            .get("identity")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
        let skey =
            validate_signer_key_id(obj.get("signerKeyId"), "FEDERATION_SIGNER_KEY_ID_INVALID")?;
        let _ = self.require_active_signer(
            &expected_peer,
            &skey,
            now_ts,
            PURPOSE_READINESS_ATTESTATION,
        )?;
        let cert_map = require_object(
            obj.get("signerCertificate").unwrap_or(&Value::Null),
            "FEDERATION_SIGNER_CERTIFICATE_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_READINESS_TIMESTAMP_INVALID")?;
        let verified = verify_federation_document(
            attestation,
            cert_map,
            peer_identity,
            READINESS_ATTESTATION_SCHEMA,
            &now_iso,
            PURPOSE_READINESS_ATTESTATION,
        )?;
        let digest = canonical_digest(&verified, "FEDERATION_READINESS_ATTESTATION_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let existing: Option<(i64, String, i64)> = tx
            .query_row(
                "SELECT high_sequence, attestation_digest, revision
                 FROM federation_readiness_sequences WHERE peer_fleet_id = ?1",
                params![expected_peer],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO federation_readiness_sequences (
                        peer_fleet_id, high_sequence, signer_key_id, attestation_digest, accepted_at, revision
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                    params![expected_peer, seq as i64, skey, digest, now_iso],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
                })?;
            }
            Some((high, ex_dig, rev)) => {
                if (seq as i64) == high {
                    if ex_dig == digest {
                        return Err(FederationNodeError::new(
                            "FEDERATION_READINESS_SEQUENCE_REPLAY",
                        ));
                    }
                    return Err(FederationNodeError::new(
                        "FEDERATION_READINESS_SEQUENCE_CONFLICT",
                    ));
                }
                if (seq as i64) < high {
                    return Err(FederationNodeError::new(
                        "FEDERATION_READINESS_SEQUENCE_REPLAY",
                    ));
                }
                tx.execute(
                    "UPDATE federation_readiness_sequences
                     SET high_sequence = ?1, signer_key_id = ?2, attestation_digest = ?3,
                         accepted_at = ?4, revision = ?5
                     WHERE peer_fleet_id = ?6 AND revision = ?7",
                    params![
                        seq as i64,
                        skey,
                        digest,
                        now_iso,
                        rev + 1,
                        expected_peer,
                        rev
                    ],
                )
                .map_err(|e| {
                    FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
                })?;
            }
        }
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(verified)
    }

    // --- Short-lived Ingress Grants & Write Reservations -------------------

    #[allow(clippy::too_many_arguments)]
    pub fn issue_ingress_grant(
        &self,
        receiver_signer: &OnlineFleetSigner,
        source_fleet_id: &str,
        session_nonce: &str,
        transfer_id: &str,
        policy_id: &str,
        backup_id: &str,
        object_set_digest: &str,
        allowed_object_prefix: &str,
        max_bytes: u64,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let source = validate_fleet(
            Some(&Value::String(source_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let destination = self.local_fleet_id().to_string();
        if source == destination {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_REFLECTION_REJECTED",
            ));
        }
        let transfer = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_INGRESS_TRANSFER_ID_INVALID",
        )?;
        let policy = validate_control(
            Some(&Value::String(policy_id.to_string())),
            "FEDERATION_INGRESS_POLICY_ID_INVALID",
        )?;
        let backup = validate_control(
            Some(&Value::String(backup_id.to_string())),
            "FEDERATION_INGRESS_BACKUP_ID_INVALID",
        )?;
        let obj_digest = validate_typed_digest(
            Some(&Value::String(object_set_digest.to_string())),
            "FEDERATION_INGRESS_OBJECT_SET_DIGEST_INVALID",
        )?;
        if !allowed_object_prefix.starts_with("federation/")
            || !allowed_object_prefix.ends_with('/')
        {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_OBJECT_PREFIX_INVALID",
            ));
        }
        if max_bytes == 0 || max_bytes > (i64::MAX as u64) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_MAX_BYTES_INVALID",
            ));
        }
        let expected_tid = derive_transfer_id(&source, &destination, &backup, &obj_digest)?;
        if transfer != expected_tid {
            return Err(FederationNodeError::new("FEDERATION_TRANSFER_ID_INVALID"));
        }
        let s_ndig = nonce_digest(session_nonce, "FEDERATION_CHALLENGE_NONCE_INVALID")?;

        let expires_ts = now_ts + DEFAULT_INGRESS_GRANT_LIFETIME_SECONDS;
        let _ = self.require_active_peer(&source)?;
        let cert =
            self.require_local_signer(receiver_signer, now_ts, expires_ts, PURPOSE_INGRESS_GRANT)?;

        let session = self
            .get_challenge(CHALLENGE_DIRECTION_INBOUND, &s_ndig)?
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_INGRESS_SESSION_NOT_AUTHENTICATED")
            })?;
        let sess_exp = parse_utc_ts(
            session.get("expiresAt"),
            "FEDERATION_INGRESS_TIMESTAMP_INVALID",
        )?;
        if session.get("state").and_then(Value::as_str) != Some(CHALLENGE_STATE_RESPONDED)
            || session.get("peerFleetId").and_then(Value::as_str) != Some(source.as_str())
            || session.get("sourceFleetId").and_then(Value::as_str) != Some(source.as_str())
            || session.get("destinationFleetId").and_then(Value::as_str)
                != Some(destination.as_str())
            || session.get("sessionPurpose").and_then(Value::as_str)
                != Some(SESSION_PURPOSE_REMOTE_CUSTODY)
            || now_ts >= sess_exp
            || expires_ts > sess_exp
        {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_SESSION_NOT_AUTHENTICATED",
            ));
        }
        if self.get_ingress_grant_by_session_nonce(&s_ndig)?.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_SESSION_REPLAY",
            ));
        }

        let grant_id = format!("grant-{}", random_hex_32()?);
        let issued_at = format_utc_ts(now_ts, "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;
        let expires_at = format_utc_ts(expires_ts, "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;
        let nonce = random_nonce_urlsafe_32()?;
        let payload = json!({
            "schema": INGRESS_GRANT_SCHEMA,
            "fleetId": destination,
            "grantId": grant_id,
            "sourceFleetId": source,
            "destinationFleetId": destination,
            "transferId": transfer,
            "policyId": policy,
            "backupId": backup,
            "objectSetDigest": obj_digest,
            "allowedObjectPrefix": allowed_object_prefix,
            "maxBytes": max_bytes,
            "issuedAt": issued_at,
            "expiresAt": expires_at,
            "nonce": nonce,
            "sessionNonceDigest": s_ndig,
            "signerCertificate": Value::Object(cert),
        });
        let grant =
            sign_federation_document(receiver_signer, &payload, Some(PURPOSE_INGRESS_GRANT))?;
        self.record_ingress_grant(&grant, now_ts)?;
        Ok(grant)
    }

    fn record_ingress_grant(&self, grant: &Value, now_ts: i64) -> Result<(), FederationNodeError> {
        let obj = require_object(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        let grant_id = obj
            .get("grantId")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_ID_INVALID"))?;
        let s_ndig = obj
            .get("sessionNonceDigest")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                FederationNodeError::new("FEDERATION_INGRESS_SESSION_NOT_AUTHENTICATED")
            })?;
        let g_nonce = obj
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_NONCE_INVALID"))?;
        let g_ndig = nonce_digest(g_nonce, "FEDERATION_INGRESS_NONCE_INVALID")?;
        let source = obj
            .get("sourceFleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let dest = obj
            .get("destinationFleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let tid = obj
            .get("transferId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let pid = obj
            .get("policyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let bid = obj
            .get("backupId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let odig = obj
            .get("objectSetDigest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let prefix = obj
            .get("allowedObjectPrefix")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let max_bytes = obj.get("maxBytes").and_then(Value::as_i64).unwrap_or(0);
        let skey = obj
            .get("signerKeyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let issued_at = obj
            .get("issuedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expires_at = obj
            .get("expiresAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let grant_json = canonical_json(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        let grant_digest = super::typed_sha256_str(grant_json.as_bytes());
        let created_at = format_utc_ts(now_ts, "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let _ = require_active_peer_tx(&tx, source)?;
        let seen_s: Option<String> = tx
            .query_row(
                "SELECT grant_id FROM federation_ingress_grants WHERE session_nonce_digest = ?1",
                params![s_ndig],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if seen_s.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_SESSION_REPLAY",
            ));
        }
        tx.execute(
            "INSERT INTO federation_ingress_grants (
                grant_id, session_nonce_digest, grant_nonce_digest,
                source_fleet_id, destination_fleet_id, transfer_id,
                policy_id, backup_id, object_set_digest, allowed_object_prefix,
                max_bytes, signer_key_id, grant_digest, grant_json, state,
                bytes_reserved, issued_at, expires_at, created_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17, ?18, 1)",
            params![
                grant_id,
                s_ndig,
                g_ndig,
                source,
                dest,
                tid,
                pid,
                bid,
                odig,
                prefix,
                max_bytes,
                skey,
                grant_digest,
                grant_json,
                INGRESS_GRANT_STATE_ACTIVE,
                issued_at,
                expires_at,
                created_at,
            ],
        )
        .map_err(|e| FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string()))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(())
    }

    pub fn verify_ingress_grant(
        &self,
        grant: &Value,
        expected: &IngressGrantExpectation<'_>,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let obj = require_object(grant, "FEDERATION_INGRESS_GRANT_DOCUMENT_INVALID")?;
        validate_exact_keys(
            obj,
            &[
                "schema",
                "fleetId",
                "grantId",
                "sourceFleetId",
                "destinationFleetId",
                "transferId",
                "policyId",
                "backupId",
                "objectSetDigest",
                "allowedObjectPrefix",
                "maxBytes",
                "issuedAt",
                "expiresAt",
                "nonce",
                "sessionNonceDigest",
                "signerCertificate",
                "signerKeyId",
                "signatureAlgorithm",
                "signature",
            ],
            "FEDERATION_INGRESS_GRANT_FIELDS_INVALID",
        )?;
        for (field, expected_val) in [
            ("fleetId", expected.destination_fleet_id),
            ("sourceFleetId", expected.source_fleet_id),
            ("destinationFleetId", expected.destination_fleet_id),
            ("transferId", expected.transfer_id),
            ("policyId", expected.policy_id),
            ("backupId", expected.backup_id),
            ("objectSetDigest", expected.object_set_digest),
        ] {
            if obj.get(field).and_then(Value::as_str) != Some(expected_val) {
                return Err(FederationNodeError::new(
                    "FEDERATION_INGRESS_GRANT_BINDING_MISMATCH",
                ));
            }
        }
        let issued_ts = parse_utc_ts(obj.get("issuedAt"), "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;
        let expires_ts =
            parse_utc_ts(obj.get("expiresAt"), "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;
        if expires_ts <= issued_ts || expires_ts - issued_ts > MAX_INGRESS_GRANT_LIFETIME_SECONDS {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_LIFETIME_INVALID",
            ));
        }
        if now_ts < issued_ts {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_FROM_FUTURE",
            ));
        }
        if now_ts >= expires_ts {
            return Err(FederationNodeError::new("FEDERATION_INGRESS_GRANT_EXPIRED"));
        }
        let dest = validate_fleet(
            Some(&Value::String(expected.destination_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let peer_rec = self.require_active_peer(&dest)?;
        let peer_identity = peer_rec
            .get("identity")
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_IDENTITY_INVALID"))?;
        let skey =
            validate_signer_key_id(obj.get("signerKeyId"), "FEDERATION_SIGNER_KEY_ID_INVALID")?;
        let _ = self.require_active_signer(&dest, &skey, now_ts, PURPOSE_INGRESS_GRANT)?;
        let cert_map = require_object(
            obj.get("signerCertificate").unwrap_or(&Value::Null),
            "FEDERATION_SIGNER_CERTIFICATE_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;
        verify_federation_document(
            grant,
            cert_map,
            peer_identity,
            INGRESS_GRANT_SCHEMA,
            &now_iso,
            PURPOSE_INGRESS_GRANT,
        )
        .map_err(FederationNodeError::from)
    }

    pub fn get_challenge(
        &self,
        direction: &str,
        nonce_digest_str: &str,
    ) -> Result<Option<Value>, FederationNodeError> {
        let conn = self.connect()?;
        let row: Option<ChallengeRow> = conn
            .query_row(
                "SELECT peer_fleet_id, source_fleet_id, destination_fleet_id, session_purpose,
                        challenge_digest, state, issued_at, expires_at, revision
                 FROM federation_challenge_journal
                 WHERE direction = ?1 AND nonce_digest = ?2",
                params![direction, nonce_digest_str],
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
                    ))
                },
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        Ok(
            row.map(|(peer, src, dst, purp, cdig, state, iat, eat, rev)| {
                json!({
                    "schema": CHALLENGE_JOURNAL_RECORD_SCHEMA,
                    "direction": direction,
                    "nonceDigest": nonce_digest_str,
                    "peerFleetId": peer,
                    "sourceFleetId": src,
                    "destinationFleetId": dst,
                    "sessionPurpose": purp,
                    "challengeDigest": cdig,
                    "state": state,
                    "issuedAt": iat,
                    "expiresAt": eat,
                    "revision": rev,
                })
            }),
        )
    }

    pub fn get_ingress_grant(&self, grant_id: &str) -> Result<Option<Value>, FederationNodeError> {
        let conn = self.connect()?;
        read_ingress_grant(&conn, "grant_id", grant_id)
    }

    pub fn get_ingress_grant_by_session_nonce(
        &self,
        session_nonce_digest: &str,
    ) -> Result<Option<Value>, FederationNodeError> {
        let conn = self.connect()?;
        read_ingress_grant(&conn, "session_nonce_digest", session_nonce_digest)
    }

    pub fn authorize_ingress_write(
        &self,
        grant_id: &str,
        write_id: &str,
        object_key: &str,
        byte_count: u64,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        if !validate_write_id(write_id) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_WRITE_ID_INVALID",
            ));
        }
        if byte_count == 0 || byte_count > (i64::MAX as u64) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_WRITE_SIZE_INVALID",
            ));
        }
        let timestamp = format_utc_ts(now_ts, "FEDERATION_INGRESS_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let grant_rec = read_ingress_grant(&tx, "grant_id", grant_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_GRANT_NOT_FOUND"))?;
        let source = grant_rec
            .get("sourceFleetId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _ = require_active_peer_tx(&tx, source)?;
        if grant_rec.get("state").and_then(Value::as_str) != Some(INGRESS_GRANT_STATE_ACTIVE) {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_GRANT_NOT_ACTIVE",
            ));
        }
        let issued = parse_utc_ts(
            grant_rec.get("issuedAt"),
            "FEDERATION_INGRESS_TIMESTAMP_INVALID",
        )?;
        let expires = parse_utc_ts(
            grant_rec.get("expiresAt"),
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
        let allowed_prefix = grant_rec
            .get("allowedObjectPrefix")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !object_key.starts_with(allowed_prefix) || object_key.contains("..") {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_OBJECT_PREFIX_MISMATCH",
            ));
        }
        if let Some(ex_w) = read_ingress_write(&tx, grant_id, write_id)? {
            if ex_w.get("objectKey").and_then(Value::as_str) != Some(object_key)
                || ex_w.get("byteCount").and_then(Value::as_u64) != Some(byte_count)
            {
                return Err(FederationNodeError::new("FEDERATION_INGRESS_WRITE_REPLAY"));
            }
            return Ok(ex_w);
        }
        let key_conflict: Option<String> = tx
            .query_row(
                "SELECT write_id FROM federation_ingress_writes WHERE grant_id = ?1 AND object_key = ?2",
                params![grant_id, object_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if key_conflict.is_some() {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_OBJECT_KEY_REPLAY",
            ));
        }
        let max_bytes = grant_rec
            .get("maxBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reserved = grant_rec
            .get("bytesReserved")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let rev = grant_rec
            .get("revision")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let new_reserved = reserved.saturating_add(byte_count);
        if new_reserved > max_bytes {
            return Err(FederationNodeError::new(
                "FEDERATION_INGRESS_MAX_BYTES_EXCEEDED",
            ));
        }

        tx.execute(
            "UPDATE federation_ingress_grants
             SET bytes_reserved = ?1, revision = revision + 1
             WHERE grant_id = ?2 AND revision = ?3 AND state = 'ACTIVE'",
            params![new_reserved as i64, grant_id, rev],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        tx.execute(
            "INSERT INTO federation_ingress_writes (
                grant_id, write_id, object_key, byte_count, bytes_reserved_after, reserved_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
            params![
                grant_id,
                write_id,
                object_key,
                byte_count as i64,
                new_reserved as i64,
                timestamp,
            ],
        )
        .map_err(|e| FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string()))?;

        let rec = read_ingress_write(&tx, grant_id, write_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_INGRESS_WRITE_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(rec)
    }

    pub fn record_replica_attestation(
        &self,
        peer_fleet_id: &str,
        transfer_id: &str,
        sequence: u64,
        attestation: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_REPLICA_ATTESTATION_TRANSFER_ID_INVALID",
        )?;
        if sequence < 1 {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_ATTESTATION_SEQUENCE_INVALID",
            ));
        }
        let att_json = canonical_json(attestation, "FEDERATION_REPLICA_ATTESTATION_INVALID")?;
        if att_json.len() > MAX_REPLICA_ATTESTATION_BYTES {
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_ATTESTATION_TOO_LARGE",
            ));
        }
        let att_digest = super::typed_sha256_str(att_json.as_bytes());
        let aobj = require_object(attestation, "FEDERATION_REPLICA_ATTESTATION_INVALID")?;
        let skey = validate_signer_key_id(
            aobj.get("signerKeyId"),
            "FEDERATION_REPLICA_ATTESTATION_RECORD_BINDING_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_TRUST_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let _ = require_active_peer_tx(&tx, &peer)?;
        let _ =
            require_active_signer_in_tx(&tx, &peer, &skey, now_ts, PURPOSE_REPLICA_ATTESTATION)?;

        let existing: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT attestation_digest, attestation_json, sequence
                 FROM federation_replica_attestations WHERE peer_fleet_id = ?1 AND transfer_id = ?2",
                params![peer, tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((ex_dig, ex_json, ex_seq)) = existing {
            if ex_dig != att_digest || ex_json != att_json || ex_seq != sequence as i64 {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_ATTESTATION_IDENTITY_CONFLICT",
                ));
            }
            return read_replica_attestation(&tx, &peer, &tid)?.ok_or_else(|| {
                FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_NOT_FOUND")
            });
        }

        let seq_conflict: Option<(String, String)> = tx
            .query_row(
                "SELECT transfer_id, attestation_digest
                 FROM federation_replica_attestations WHERE peer_fleet_id = ?1 AND sequence = ?2",
                params![peer, sequence as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((other_tid, other_dig)) = seq_conflict {
            if other_tid != tid || other_dig != att_digest {
                return Err(FederationNodeError::new(
                    "FEDERATION_REPLICA_ATTESTATION_SEQUENCE_CONFLICT",
                ));
            }
            return Err(FederationNodeError::new(
                "FEDERATION_REPLICA_ATTESTATION_SEQUENCE_REPLAY",
            ));
        }

        tx.execute(
            "INSERT INTO federation_replica_attestations (
                peer_fleet_id, transfer_id, sequence, signer_key_id,
                attestation_digest, attestation_json, accepted_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            params![
                peer,
                tid,
                sequence as i64,
                skey,
                att_digest,
                att_json,
                now_iso
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        let record = read_replica_attestation(&tx, &peer, &tid)?
            .ok_or_else(|| FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }

    pub fn get_replica_attestation(
        &self,
        peer_fleet_id: &str,
        transfer_id: &str,
    ) -> Result<Option<Value>, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATION_REPLICA_ATTESTATION_TRANSFER_ID_INVALID",
        )?;
        let conn = self.connect()?;
        read_replica_attestation(&conn, &peer, &tid)
    }

    pub fn record_dr_attestation(
        &self,
        peer_fleet_id: &str,
        restore_id: &str,
        transfer_id: &str,
        sequence: u64,
        attestation: &Value,
        now_ts: i64,
    ) -> Result<Value, FederationNodeError> {
        let peer = validate_fleet(
            Some(&Value::String(peer_fleet_id.to_string())),
            "FEDERATION_PEER_FLEET_ID_INVALID",
        )?;
        let tid = validate_typed_digest(
            Some(&Value::String(transfer_id.to_string())),
            "FEDERATED_DR_TRANSFER_ID_INVALID",
        )?;
        if sequence < 1 {
            return Err(FederationNodeError::new(
                "FEDERATED_DR_ATTESTATION_SEQUENCE_INVALID",
            ));
        }
        let att_json = canonical_json(attestation, "FEDERATED_DR_ATTESTATION_INVALID")?;
        if att_json.len() > MAX_DR_ATTESTATION_BYTES {
            return Err(FederationNodeError::new(
                "FEDERATED_DR_ATTESTATION_TOO_LARGE",
            ));
        }
        let att_digest = super::typed_sha256_str(att_json.as_bytes());
        let aobj = require_object(attestation, "FEDERATED_DR_ATTESTATION_INVALID")?;
        let skey = validate_signer_key_id(
            aobj.get("signerKeyId"),
            "FEDERATED_DR_ATTESTATION_RECORD_BINDING_INVALID",
        )?;
        let now_iso = format_utc_ts(now_ts, "FEDERATION_TRUST_TIMESTAMP_INVALID")?;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        let _ = require_active_peer_tx(&tx, &peer)?;
        let _ = require_active_signer_in_tx(&tx, &peer, &skey, now_ts, PURPOSE_DR_ATTESTATION)?;

        let existing: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT attestation_digest, attestation_json, sequence, transfer_id
                 FROM federation_dr_attestations WHERE peer_fleet_id = ?1 AND restore_id = ?2",
                params![peer, restore_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((ex_dig, ex_json, ex_seq, ex_tid)) = existing {
            if ex_dig != att_digest
                || ex_json != att_json
                || ex_seq != sequence as i64
                || ex_tid != tid
            {
                return Err(FederationNodeError::new(
                    "FEDERATED_DR_ATTESTATION_IDENTITY_CONFLICT",
                ));
            }
            return read_dr_attestation(&tx, &peer, restore_id)?
                .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_ATTESTATION_NOT_FOUND"));
        }

        let seq_conflict: Option<(String, String)> = tx
            .query_row(
                "SELECT restore_id, attestation_digest
                 FROM federation_dr_attestations WHERE peer_fleet_id = ?1 AND sequence = ?2",
                params![peer, sequence as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
            })?;
        if let Some((other_rid, other_dig)) = seq_conflict {
            if other_rid != restore_id || other_dig != att_digest {
                return Err(FederationNodeError::new(
                    "FEDERATED_DR_ATTESTATION_SEQUENCE_CONFLICT",
                ));
            }
            return Err(FederationNodeError::new(
                "FEDERATED_DR_ATTESTATION_SEQUENCE_REPLAY",
            ));
        }

        tx.execute(
            "INSERT INTO federation_dr_attestations (
                peer_fleet_id, restore_id, transfer_id, sequence, signer_key_id,
                attestation_digest, attestation_json, accepted_at, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)",
            params![
                peer,
                restore_id,
                tid,
                sequence as i64,
                skey,
                att_digest,
                att_json,
                now_iso
            ],
        )
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        let record = read_dr_attestation(&tx, &peer, restore_id)?
            .ok_or_else(|| FederationNodeError::new("FEDERATED_DR_ATTESTATION_NOT_FOUND"))?;
        tx.commit().map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
        Ok(record)
    }
}

pub fn validate_exact_keys(
    map: &Map<String, Value>,
    expected: &[&str],
    code: &str,
) -> Result<(), FederationNodeError> {
    if map.len() != expected.len() {
        return Err(FederationNodeError::new(code));
    }
    let set: HashSet<&str> = expected.iter().copied().collect();
    if !map.keys().all(|k| set.contains(k.as_str())) {
        return Err(FederationNodeError::new(code));
    }
    Ok(())
}

pub fn validate_peer_metadata(value: &Value) -> Result<Value, FederationNodeError> {
    let map = require_object(value, "FEDERATION_PEER_METADATA_INVALID")?;
    validate_exact_keys(
        map,
        &["jurisdiction", "provider", "region", "siteClass"],
        "FEDERATION_PEER_METADATA_INVALID",
    )?;
    let mut normalized = Map::new();
    for field in ["jurisdiction", "provider", "region", "siteClass"] {
        let s = map
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| {
                !s.is_empty()
                    && *s == s.trim()
                    && s.chars().count() <= 256
                    && !s.chars().any(|c| c < '\u{20}' || c == '\u{7f}')
            })
            .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_METADATA_INVALID"))?;
        normalized.insert(field.to_string(), Value::String(s.to_string()));
    }
    Ok(Value::Object(normalized))
}

fn validate_write_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .skip(1)
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

type ChallengeRow = (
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
type PeerRecordRow = (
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
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    String,
);
type SignerRecordRow = (
    String,
    String,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
);
type IngressGrantRow = (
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
    i64,
    String,
    String,
    String,
    i64,
);
type ReplicaAttestationRow = (String, String, i64, String, String, String, String, i64);
type DrAttestationRow = (
    String,
    String,
    String,
    i64,
    String,
    String,
    String,
    String,
    i64,
);

fn read_peer_record(
    conn: &Connection,
    peer_fleet_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<PeerRecordRow> = conn
        .query_row(
            "SELECT peer_fleet_id, root_key_id, root_fingerprint,
                    identity_digest, identity_json, metadata_digest, metadata_json,
                    state, pinned_by, state_reason, pinned_at,
                    verified_at, activated_at, suspended_at, revoked_at, revision, updated_at
             FROM federation_peer_trust WHERE peer_fleet_id = ?1",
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
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                    r.get(15)?,
                    r.get(16)?,
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
    let Some((
        pfid,
        rkid,
        rfp,
        idig,
        ijson,
        mdig,
        mjson,
        state,
        pinned_by,
        state_reason,
        pinned_at,
        verified_at,
        activated_at,
        suspended_at,
        revoked_at,
        revision,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let identity: Value = serde_json::from_str(&ijson)
        .map_err(|_| FederationNodeError::new("FEDERATION_PEER_COMMITMENT_INVALID"))?;
    if canonical_digest(&identity, "FEDERATION_PEER_COMMITMENT_INVALID")? != idig {
        return Err(FederationNodeError::new(
            "FEDERATION_PEER_COMMITMENT_INVALID",
        ));
    }
    let metadata: Value = serde_json::from_str(&mjson)
        .map_err(|_| FederationNodeError::new("FEDERATION_PEER_COMMITMENT_INVALID"))?;
    if canonical_digest(&metadata, "FEDERATION_PEER_COMMITMENT_INVALID")? != mdig {
        return Err(FederationNodeError::new(
            "FEDERATION_PEER_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": PEER_TRUST_RECORD_SCHEMA,
        "peerFleetId": pfid,
        "rootKeyId": rkid,
        "rootFingerprint": rfp,
        "identityDigest": idig,
        "identity": identity,
        "metadataDigest": mdig,
        "pinnedMetadata": metadata,
        "state": state,
        "pinnedBy": pinned_by,
        "stateReason": state_reason,
        "pinnedAt": pinned_at,
        "verifiedAt": verified_at,
        "activatedAt": activated_at,
        "suspendedAt": suspended_at,
        "revokedAt": revoked_at,
        "revision": revision,
        "updatedAt": updated_at,
    })))
}

fn require_active_peer_tx(
    conn: &Connection,
    peer_fleet_id: &str,
) -> Result<Value, FederationNodeError> {
    let record = read_peer_record(conn, peer_fleet_id)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_PEER_NOT_PINNED"))?;
    match record.get("state").and_then(Value::as_str) {
        Some(STATE_ACTIVE) => Ok(record),
        Some(STATE_REVOKED) => Err(FederationNodeError::new("FEDERATION_PEER_REVOKED")),
        _ => Err(FederationNodeError::new("FEDERATION_PEER_NOT_ACTIVE")),
    }
}

fn read_signer_record(
    conn: &Connection,
    peer_fleet_id: &str,
    signer_key_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<SignerRecordRow> = conn
        .query_row(
            "SELECT peer_fleet_id, signer_key_id, certificate_sequence, certificate_digest,
                    certificate_json, accepted_by, accepted_at, revoked_at, revoked_by,
                    revocation_reason, revision
             FROM federation_online_signers WHERE peer_fleet_id = ?1 AND signer_key_id = ?2",
            params![peer_fleet_id, signer_key_id],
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
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
    let Some((pfid, skey, seq, cdig, cjson, acc_by, acc_at, rev_at, rev_by, rev_reason, rev)) = row
    else {
        return Ok(None);
    };
    let cert: Value = serde_json::from_str(&cjson)
        .map_err(|_| FederationNodeError::new("FEDERATION_SIGNER_COMMITMENT_INVALID"))?;
    if canonical_digest(&cert, "FEDERATION_SIGNER_COMMITMENT_INVALID")? != cdig {
        return Err(FederationNodeError::new(
            "FEDERATION_SIGNER_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": ONLINE_SIGNER_TRUST_RECORD_SCHEMA,
        "peerFleetId": pfid,
        "signerKeyId": skey,
        "certificateSequence": seq,
        "certificateDigest": cdig,
        "certificate": cert,
        "acceptedBy": acc_by,
        "acceptedAt": acc_at,
        "revokedAt": rev_at,
        "revokedBy": rev_by,
        "revocationReason": rev_reason,
        "active": rev_at.is_none(),
        "revision": rev,
    })))
}

fn require_active_signer_in_tx(
    conn: &Connection,
    peer_fleet_id: &str,
    signer_key_id: &str,
    at_ts: i64,
    required_purpose: &str,
) -> Result<Value, FederationNodeError> {
    let record = read_signer_record(conn, peer_fleet_id, signer_key_id)?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_NOT_ACCEPTED"))?;
    if record.get("revokedAt").is_some_and(|v| !v.is_null()) {
        return Err(FederationNodeError::new("FEDERATION_SIGNER_REVOKED"));
    }
    let cert = record
        .get("certificate")
        .and_then(Value::as_object)
        .ok_or_else(|| FederationNodeError::new("FEDERATION_SIGNER_CERTIFICATE_INVALID"))?;
    let not_before = parse_utc_ts(
        cert.get("notBefore"),
        "FEDERATION_SIGNER_CERTIFICATE_TIMESTAMP_INVALID",
    )?;
    let expires_at = parse_utc_ts(
        cert.get("expiresAt"),
        "FEDERATION_SIGNER_CERTIFICATE_TIMESTAMP_INVALID",
    )?;
    if at_ts < not_before {
        return Err(FederationNodeError::new("FEDERATION_SIGNER_NOT_YET_VALID"));
    }
    if at_ts >= expires_at {
        return Err(FederationNodeError::new("FEDERATION_SIGNER_EXPIRED"));
    }
    let purposes_ok = cert
        .get("purposes")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(required_purpose)));
    if !purposes_ok {
        return Err(FederationNodeError::new(
            "FEDERATION_SIGNER_PURPOSE_UNAUTHORIZED",
        ));
    }
    Ok(record)
}

fn read_ingress_grant(
    conn: &Connection,
    column: &str,
    value: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let sql = format!(
        "SELECT grant_id, session_nonce_digest, grant_nonce_digest,
                source_fleet_id, destination_fleet_id, transfer_id,
                policy_id, backup_id, object_set_digest, allowed_object_prefix,
                max_bytes, signer_key_id, grant_digest, grant_json, state,
                bytes_reserved, issued_at, expires_at, created_at, revision
         FROM federation_ingress_grants WHERE {column} = ?1"
    );
    let row: Option<IngressGrantRow> = conn
        .query_row(&sql, params![value], |r| {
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
            ))
        })
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
    let Some((
        grant_id,
        s_ndig,
        g_ndig,
        source,
        dest,
        tid,
        pid,
        bid,
        odig,
        prefix,
        max_b,
        skey,
        gdig,
        gjson,
        state,
        reserved,
        iat,
        eat,
        cat,
        rev,
    )) = row
    else {
        return Ok(None);
    };
    let grant: Value = serde_json::from_str(&gjson)
        .map_err(|_| FederationNodeError::new("FEDERATION_INGRESS_GRANT_COMMITMENT_INVALID"))?;
    let canonical = canonical_bytes(&grant)
        .map_err(|_| FederationNodeError::new("FEDERATION_INGRESS_GRANT_COMMITMENT_INVALID"))?;
    if format!("sha256:{}", sha256_hex(&canonical)) != gdig {
        return Err(FederationNodeError::new(
            "FEDERATION_INGRESS_GRANT_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": INGRESS_GRANT_RECORD_SCHEMA,
        "grantId": grant_id,
        "sessionNonceDigest": s_ndig,
        "grantNonceDigest": g_ndig,
        "sourceFleetId": source,
        "destinationFleetId": dest,
        "transferId": tid,
        "policyId": pid,
        "backupId": bid,
        "objectSetDigest": odig,
        "allowedObjectPrefix": prefix,
        "maxBytes": max_b,
        "signerKeyId": skey,
        "grantDigest": gdig,
        "grant": grant,
        "state": state,
        "bytesReserved": reserved,
        "issuedAt": iat,
        "expiresAt": eat,
        "createdAt": cat,
        "revision": rev,
    })))
}

fn read_ingress_write(
    conn: &Connection,
    grant_id: &str,
    write_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<(String, String, String, i64, i64, String, i64)> = conn
        .query_row(
            "SELECT grant_id, write_id, object_key, byte_count, bytes_reserved_after, reserved_at, revision
             FROM federation_ingress_writes WHERE grant_id = ?1 AND write_id = ?2",
            params![grant_id, write_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()
        .map_err(|e| FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string()))?;
    Ok(row.map(|(gid, wid, ok, bc, bra, ra, rev)| {
        json!({
            "schema": INGRESS_WRITE_RESERVATION_SCHEMA,
            "grantId": gid,
            "writeId": wid,
            "objectKey": ok,
            "byteCount": bc,
            "bytesReservedAfter": bra,
            "reservedAt": ra,
            "revision": rev,
        })
    }))
}

fn read_replica_attestation(
    conn: &Connection,
    peer: &str,
    tid: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<ReplicaAttestationRow> = conn
        .query_row(
            "SELECT peer_fleet_id, transfer_id, sequence, signer_key_id,
                    attestation_digest, attestation_json, accepted_at, revision
             FROM federation_replica_attestations WHERE peer_fleet_id = ?1 AND transfer_id = ?2",
            params![peer, tid],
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
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
    let Some((pfid, trid, seq, skey, adig, ajson, acc, rev)) = row else {
        return Ok(None);
    };
    let attestation: Value = serde_json::from_str(&ajson).map_err(|_| {
        FederationNodeError::new("FEDERATION_REPLICA_ATTESTATION_COMMITMENT_INVALID")
    })?;
    if canonical_digest(
        &attestation,
        "FEDERATION_REPLICA_ATTESTATION_COMMITMENT_INVALID",
    )? != adig
    {
        return Err(FederationNodeError::new(
            "FEDERATION_REPLICA_ATTESTATION_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": REPLICA_ATTESTATION_RECORD_SCHEMA,
        "peerFleetId": pfid,
        "transferId": trid,
        "sequence": seq,
        "signerKeyId": skey,
        "attestationDigest": adig,
        "attestation": attestation,
        "acceptedAt": acc,
        "revision": rev,
    })))
}

fn read_dr_attestation(
    conn: &Connection,
    peer: &str,
    restore_id: &str,
) -> Result<Option<Value>, FederationNodeError> {
    let row: Option<DrAttestationRow> = conn
        .query_row(
            "SELECT peer_fleet_id, restore_id, transfer_id, sequence, signer_key_id,
                    attestation_digest, attestation_json, accepted_at, revision
             FROM federation_dr_attestations WHERE peer_fleet_id = ?1 AND restore_id = ?2",
            params![peer, restore_id],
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
                ))
            },
        )
        .optional()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_TRUST_DB_ERROR", e.to_string())
        })?;
    let Some((pfid, rid, tid, seq, skey, adig, ajson, acc, rev)) = row else {
        return Ok(None);
    };
    let attestation: Value = serde_json::from_str(&ajson)
        .map_err(|_| FederationNodeError::new("FEDERATED_DR_ATTESTATION_COMMITMENT_INVALID"))?;
    if canonical_digest(&attestation, "FEDERATED_DR_ATTESTATION_COMMITMENT_INVALID")? != adig {
        return Err(FederationNodeError::new(
            "FEDERATED_DR_ATTESTATION_COMMITMENT_INVALID",
        ));
    }
    Ok(Some(json!({
        "schema": DR_ATTESTATION_RECORD_SCHEMA,
        "peerFleetId": pfid,
        "restoreId": rid,
        "transferId": tid,
        "sequence": seq,
        "signerKeyId": skey,
        "attestationDigest": adig,
        "attestation": attestation,
        "acceptedAt": acc,
        "revision": rev,
    })))
}

// Keep unused Transaction import satisfied cleanly if refactored
#[allow(dead_code)]
fn _tx_marker(_: &Transaction<'_>) {}

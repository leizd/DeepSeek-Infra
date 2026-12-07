use std::sync::Mutex;

use deepseek_federation::attestation::derive_transfer_id;
use deepseek_federation::{
    OnlineFleetSigner, create_fleet_root_and_signer_material, create_fleet_signer_material,
    load_online_signer,
};
use deepseek_policy::app_error::AppError;
use deepseek_policy::backup_retention::chrono::{Duration as ChronoDuration, Utc};
use deepseek_policy::backup_unlock::ephemeral_identity;
use deepseek_storage::object_set::{OBJECT_SET_SCHEMA, ObjectInventoryEntry, ObjectSet};
use deepseek_storage::receipt::{
    COMMIT_SCHEMA_VERSION, CommitV4, GENESIS_COMMIT_HASH, RECEIPT_SCHEMA_VERSION, ReceiptV4,
    slot_digest,
};
use deepseek_worker::federation_node::custody_dr::{
    COLD_CUSTODY, FederatedDrDrillContext, FederatedDurabilityLedger,
    FederationCustodyCapabilityRegistry, RECOVERY_CAPABLE, RecoveryIdentityVault,
    run_federated_dr_drill, verify_and_record_dr_drill_attestation,
    verify_and_record_replica_attestation,
};
use deepseek_worker::federation_node::journal::{
    FederatedTransferJournal, STATE_GRANT_REQUESTED, STATE_GRANT_VERIFIED, STATE_LOCAL_RECORDED,
    STATE_PROPOSED, STATE_REMOTE_COMMITTED, STATE_REMOTE_VERIFYING, STATE_SUCCEEDED,
    STATE_TRANSFERRING, TRANSFER_STATES, TransferMetadata, state_index,
};
use deepseek_worker::federation_node::node::FederationNodeState;
use deepseek_worker::federation_node::receiver::{
    FederatedReplicaReceiver, ReplicaCommitOutput, commit_federated_replica,
    issue_replica_attestation, normalize_failure_domain_metadata,
};
use deepseek_worker::federation_node::trust::{
    CHALLENGE_DIRECTION_INBOUND, CHALLENGE_DIRECTION_OUTBOUND, IngressGrantExpectation,
    PeerTrustRegistry, SESSION_PURPOSE_FEDERATED_DR, SESSION_PURPOSE_READINESS_EXCHANGE,
    SESSION_PURPOSE_REMOTE_CUSTODY, validate_exact_keys, validate_peer_metadata,
};
use deepseek_worker::federation_node::{
    FederationNode, FederationNodeError, NODE_CONFIG_SCHEMA, app_error_to_domain,
    canonical_bytes_for_digest, canonical_digest, canonical_json, check_secret_free,
    constant_time_eq, decode_base64_strict, decode_hex, domain_http_status, encode_base64,
    encode_hex, exact_object, format_utc_ts, is_upper_domain_code, load_federation_node,
    nonce_digest, now_utc_iso, now_utc_ts, open_sqlite, parse_utc_ts, plain_sha256_hex,
    positive_u64, random_hex_32, random_nonce_urlsafe_32, require_object, typed_sha256_str,
    validate_audit_text, validate_control, validate_failure_domain_str, validate_fleet,
    validate_plain_digest, validate_signer_key_id, validate_typed_digest,
};
use serde_json::{Map, Value, json};
use zeroize::Zeroizing;

const TEST_SIGNER_PASS: &[u8] = b"unit-signer-passphrase-1234";

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, String)]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut saved = Vec::with_capacity(vars.len());
        for (name, value) in vars {
            saved.push(((*name).to_string(), std::env::var(name).ok()));
            if value.is_empty() {
                unsafe { std::env::remove_var(name) };
            } else {
                unsafe { std::env::set_var(name, value) };
            }
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(old) => unsafe { std::env::set_var(name, old) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

fn valid_timestamps() -> (i64, String, String, String) {
    let now = Utc::now();
    let now_ts = now.timestamp();
    let now_iso = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let nb = (now - ChronoDuration::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let exp = (now + ChronoDuration::hours(24))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    (now_ts, now_iso, nb, exp)
}

fn make_fleet(
    fleet_id: &str,
    nb: &str,
    exp: &str,
    now_iso: &str,
) -> (Value, Value, OnlineFleetSigner) {
    let (identity, bundle) =
        create_fleet_signer_material(fleet_id, TEST_SIGNER_PASS, 1, nb, exp).unwrap();
    let signer = load_online_signer(&bundle, TEST_SIGNER_PASS, &identity, now_iso).unwrap();
    (identity, bundle, signer)
}

fn meta_sample(region: &str) -> Value {
    json!({
        "jurisdiction": "cn",
        "provider": "minio",
        "region": region,
        "siteClass": "region",
    })
}

fn readiness_sample() -> Value {
    json!({
        "wireCompatibility": ["object-set-v1", "receipt-v4", "commit-v4", "fastcdc-v3"],
        "availableFailureDomains": ["az-1"],
        "forecastHeadroom": 1000,
        "costClass": "standard",
        "readiness": "READY",
    })
}

fn build_synthetic_package(
    now_iso: &str,
    policy_id: &str,
    backup_id: &str,
) -> (Vec<u8>, Vec<u8>, ReceiptV4, Value, CommitV4, Vec<u8>) {
    let control_bytes = br#"{"schema":"object-set-control-v1","backupId":"bk_unit_1"}"#.to_vec();
    let payload_bytes = b"federated-unit-test-encrypted-component-payload-0123456789".to_vec();
    let control_digest = plain_sha256_hex(&control_bytes);
    let payload_digest = plain_sha256_hex(&payload_bytes);
    let objects = vec![
        ObjectInventoryEntry {
            digest: control_digest.clone(),
            size: control_bytes.len() as u64,
        },
        ObjectInventoryEntry {
            digest: payload_digest,
            size: payload_bytes.len() as u64,
        },
    ];
    let obj_set = ObjectSet::try_new(objects.clone()).unwrap();
    let object_set_digest = obj_set.compute_digest();
    let total_size = obj_set.total_size().unwrap();
    let receipt = ReceiptV4 {
        backup_id: backup_id.to_string(),
        base_backup_id: None,
        chain_depth: 0,
        chunk_protocol: None,
        control_object_digest: control_digest.clone(),
        created_at: now_iso.to_string(),
        creation_verified: true,
        lineage_id: None,
        object_set_digest: object_set_digest.clone(),
        objects,
        parent_backup_id: None,
        pinned: false,
        policy_id: policy_id.to_string(),
        run_id: "run-unit-1".to_string(),
        schedule_slot: "2026-11-29T12:00Z".to_string(),
        schema_version: RECEIPT_SCHEMA_VERSION,
        size: total_size,
        snapshot_kind: "full".to_string(),
        storage_protocol: OBJECT_SET_SCHEMA.to_string(),
        target_id: "s3-b".to_string(),
    };
    receipt.validate().unwrap();
    let receipt_bytes = receipt.canonical_bytes().unwrap();
    let receipt_value: Value = serde_json::from_slice(&receipt_bytes).unwrap();
    let receipt_digest = receipt.digest().unwrap();
    let mut commit = CommitV4 {
        backup_id: backup_id.to_string(),
        commit_hash: String::new(),
        control_object_digest: control_digest,
        fencing_token: 1,
        object_set_digest,
        policy_id: policy_id.to_string(),
        previous_commit_hash: GENESIS_COMMIT_HASH.to_string(),
        receipt_digest,
        run_id: "run-unit-1".to_string(),
        schedule_slot: "2026-11-29T12:00Z".to_string(),
        schema_version: COMMIT_SCHEMA_VERSION,
        slot_digest: slot_digest("2026-11-29T12:00Z"),
        storage_protocol: OBJECT_SET_SCHEMA.to_string(),
        target_generation: 1,
    };
    commit.commit_hash = commit.compute_hash().unwrap();
    commit
        .validate_against_receipt(&receipt, &receipt_bytes)
        .unwrap();
    let commit_bytes = commit.canonical_bytes().unwrap();
    (
        control_bytes,
        payload_bytes,
        receipt,
        receipt_value,
        commit,
        commit_bytes,
    )
}

fn advance_sequentially(
    journal: &FederatedTransferJournal,
    transfer_id: &str,
    target_state: &str,
    now_ts: i64,
) {
    let target_idx = state_index(target_state).unwrap();
    loop {
        let cur = journal.get_transfer(transfer_id).unwrap().unwrap();
        let cur_state = cur["state"].as_str().unwrap();
        let cur_idx = state_index(cur_state).unwrap();
        if cur_idx >= target_idx {
            break;
        }
        let next_state = TRANSFER_STATES[cur_idx + 1];
        let rev = cur["revision"].as_u64().unwrap();
        journal
            .advance_transfer(
                transfer_id,
                rev,
                next_state,
                &json!({"step": next_state}),
                now_ts,
            )
            .unwrap();
    }
}

#[test]
fn mod_helpers_and_validation_matrix() {
    let tmp = tempfile::tempdir().unwrap();

    // Error constructors + status mapping
    let e1 = FederationNodeError::new("FEDERATION_OPERATOR_AUTH_REQUIRED");
    assert_eq!(e1.http_status(), 401);
    assert!(e1.to_string().contains("FEDERATION_OPERATOR_AUTH_REQUIRED"));
    let e2 = FederationNodeError::with_message("FEDERATION_ITEM_NOT_FOUND", "gone");
    assert_eq!(e2.http_status(), 404);
    assert_eq!(e2.message, "gone");
    let e3 = FederationNodeError::with_status("FEDERATION_CUSTOM", 418);
    assert_eq!(e3.http_status(), 418);

    assert_eq!(
        domain_http_status("FEDERATION_OPERATOR_LOOPBACK_REQUIRED"),
        403
    );
    assert_eq!(domain_http_status("FEDERATION_PEER_REVOKED"), 403);
    assert_eq!(domain_http_status("FEDERATION_PEER_NOT_ACTIVE"), 403);
    assert_eq!(domain_http_status("FEDERATION_THING_TOO_LARGE"), 413);
    assert_eq!(domain_http_status("FEDERATION_COMPONENT_TOO_LARGE"), 413);
    assert_eq!(domain_http_status("FEDERATION_QUOTA_EXCEEDED"), 409);
    assert_eq!(domain_http_status("FEDERATION_MISSING_NOT_FOUND"), 404);
    assert_eq!(domain_http_status("FEDERATION_CONFLICT_ERROR"), 409);

    assert!(is_upper_domain_code("FEDERATION_VALID_CODE_1"));
    assert!(!is_upper_domain_code("not_upper"));
    assert!(!is_upper_domain_code(""));

    let d_invalid = app_error_to_domain(&AppError::invalid_payload("bad"), "FEDERATION_FALLBACK");
    assert!(!d_invalid.code.is_empty());
    let d_not_found = app_error_to_domain(&AppError::not_found("miss"), "FEDERATION_FALLBACK");
    assert!(!d_not_found.code.is_empty());

    // Canonical + digests + secret checks
    let obj = json!({"b": 1, "a": 2});
    let canon = canonical_json(&obj, "ERR_CANON").unwrap();
    assert_eq!(canon, r#"{"a":2,"b":1}"#);
    assert!(
        canonical_digest(&obj, "ERR_CANON")
            .unwrap()
            .starts_with("sha256:")
    );
    assert_eq!(
        canonical_bytes_for_digest(&obj, "ERR_CANON").unwrap(),
        canon.as_bytes()
    );
    assert_eq!(plain_sha256_hex(b"abc").len(), 64);
    assert!(typed_sha256_str(b"abc").starts_with("sha256:"));

    assert!(check_secret_free(&json!({"safe": "value"}), "ERR_SEC").is_ok());
    assert!(check_secret_free(&json!({"privateKey": "ed25519-secret"}), "ERR_SEC").is_err());

    // String & digest validators
    assert_eq!(
        validate_fleet(Some(&json!("fleet-a")), "ERR_F").unwrap(),
        "fleet-a"
    );
    assert!(validate_fleet(None, "ERR_F").is_err());
    assert!(validate_fleet(Some(&json!("Fleet_Invalid!")), "ERR_F").is_err());
    assert!(validate_fleet(Some(&json!("")), "ERR_F").is_err());

    assert_eq!(
        validate_control(Some(&json!("pol_1-a")), "ERR_C").unwrap(),
        "pol_1-a"
    );
    assert!(validate_control(Some(&json!("../bad")), "ERR_C").is_err());
    assert!(validate_control(Some(&json!(" bad ")), "ERR_C").is_err());

    let plain_dig = plain_sha256_hex(b"hello");
    let typed_dig = format!("sha256:{plain_dig}");
    assert_eq!(
        validate_typed_digest(Some(&json!(typed_dig)), "ERR_TD").unwrap(),
        typed_dig
    );
    assert!(validate_typed_digest(Some(&json!("sha256:short")), "ERR_TD").is_err());
    assert_eq!(
        validate_plain_digest(Some(&json!(plain_dig)), "ERR_PD").unwrap(),
        plain_dig
    );
    assert!(validate_plain_digest(Some(&json!("ZZZ")), "ERR_PD").is_err());

    let fd_str = format!("federation-peer-domain:sha256:{plain_dig}");
    assert_eq!(
        validate_failure_domain_str(Some(&json!(fd_str)), "ERR_FD").unwrap(),
        fd_str
    );
    assert!(validate_failure_domain_str(Some(&json!(" az-1")), "ERR_FD").is_err());

    let valid_skey = "fed-signer-0123456789abcdef01234567";
    assert_eq!(
        validate_signer_key_id(Some(&json!(valid_skey)), "ERR_SK").unwrap(),
        valid_skey
    );
    assert!(validate_signer_key_id(Some(&json!("")), "ERR_SK").is_err());

    assert_eq!(
        validate_audit_text(Some(&json!("operator-a")), "ERR_AT").unwrap(),
        "operator-a"
    );
    assert!(validate_audit_text(Some(&json!("bad\x07ctrl")), "ERR_AT").is_err());

    // Numbers, objects, timestamps, binary encoding, sqlite
    assert_eq!(positive_u64(Some(&json!(42)), "ERR_NUM").unwrap(), 42);
    assert!(positive_u64(Some(&json!(0)), "ERR_NUM").is_err());
    assert!(positive_u64(Some(&json!(true)), "ERR_NUM").is_err());

    let obj_val = json!({"k1": 1, "k2": 2});
    let map = exact_object(&obj_val, &["k1", "k2"], "ERR_OBJ").unwrap();
    assert_eq!(map.len(), 2);
    assert!(exact_object(&json!({"k1": 1}), &["k1", "k2"], "ERR_OBJ").is_err());
    assert!(require_object(&json!([1, 2]), "ERR_OBJ").is_err());

    let now_s = now_utc_ts();
    let iso = format_utc_ts(now_s, "ERR_TS").unwrap();
    assert_eq!(parse_utc_ts(Some(&json!(iso)), "ERR_TS").unwrap(), now_s);
    assert!(parse_utc_ts(Some(&json!("not-a-timestamp")), "ERR_TS").is_err());
    assert!(!now_utc_iso().unwrap().is_empty());

    let raw = b"hello-fed";
    let b64 = encode_base64(raw);
    assert_eq!(
        decode_base64_strict(Some(&json!(b64)), "ERR_B64").unwrap(),
        raw
    );
    assert!(decode_base64_strict(Some(&json!("!!!")), "ERR_B64").is_err());

    let rhex = random_hex_32().unwrap();
    assert_eq!(decode_hex(&rhex).unwrap().len(), 16);
    assert_eq!(encode_hex(&decode_hex(&rhex).unwrap()), rhex);
    assert!(decode_hex("abc").is_none());

    let nonce = random_nonce_urlsafe_32().unwrap();
    assert!(
        nonce_digest(&nonce, "ERR_N")
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(constant_time_eq(b"secret", b"secret"));
    assert!(!constant_time_eq(b"secret", b"Secret"));
    assert!(!constant_time_eq(b"secret", b"short"));

    assert!(open_sqlite(&tmp.path().join("sub/unit.sqlite3"), "ERR_SQL").is_ok());
}

#[test]
fn journal_state_machine_and_reconciliation_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let (now_ts, now_iso, nb, exp) = valid_timestamps();
    let (id_a, _, _) = make_fleet("fleet-a", &nb, &exp, &now_iso);
    let (id_b, _, _) = make_fleet("fleet-b", &nb, &exp, &now_iso);

    // Open validation & identity conflict
    assert!(FederatedTransferJournal::open(&tmp.path().join("bad.sqlite3"), json!({})).is_err());
    let ja_path = tmp.path().join("ja.sqlite3");
    let ja = FederatedTransferJournal::open(&ja_path, id_a.clone()).unwrap();
    assert_eq!(ja.local_fleet_id(), "fleet-a");
    assert_eq!(ja.local_identity(), &id_a);
    assert_eq!(ja.db_path(), ja_path);
    assert!(FederatedTransferJournal::open(&ja_path, id_b.clone()).is_err());

    let osd = typed_sha256_str(b"object-set-1");
    assert!(
        ja.propose_transfer("fleet-b", "fleet-a", "pol_1", "bk_1", &osd, now_ts)
            .is_err()
    );
    assert!(
        ja.propose_transfer("fleet-a", "fleet-a", "pol_1", "bk_1", &osd, now_ts)
            .is_err()
    );
    let proposed = ja
        .propose_transfer("fleet-a", "fleet-b", "pol_1", "bk_1", &osd, now_ts)
        .unwrap();
    let tid = proposed["transferId"].as_str().unwrap().to_string();
    assert_eq!(proposed["state"], STATE_PROPOSED);

    // Error branches on advance_transfer
    assert!(
        ja.advance_transfer(&tid, 99, STATE_GRANT_REQUESTED, &json!({}), now_ts)
            .is_err()
    );
    assert!(
        ja.advance_transfer(&tid, 1, "INVALID_STATE", &json!({}), now_ts)
            .is_err()
    );
    assert!(
        ja.advance_transfer(&tid, 1, STATE_SUCCEEDED, &json!({}), now_ts)
            .is_err()
    );

    advance_sequentially(&ja, &tid, STATE_REMOTE_VERIFYING, now_ts);
    let events = ja.list_transfer_events(&tid).unwrap();
    assert!(events.len() >= 5);
    assert!(events[0]["sequence"].as_i64().unwrap() >= 1);
    assert!(events[0].get("eventSequence").is_none());
    assert_eq!(
        events[0]["stateDetails"],
        json!({"identityDigest": proposed["identityDigest"]})
    );
    let sqlite_conn = open_sqlite(&ja_path, "ERR_SQL").unwrap();
    let stored_payload_json: String = sqlite_conn
        .query_row(
            "SELECT state_payload_json FROM federation_transfers WHERE transfer_id = ?1",
            rusqlite::params![&tid],
            |row| row.get(0),
        )
        .unwrap();
    let stored_payload: Value = serde_json::from_str(&stored_payload_json).unwrap();
    assert_eq!(stored_payload["schema"], "federated-transfer-state-v1");
    assert_eq!(stored_payload["transferId"], tid);
    assert_eq!(stored_payload["state"], STATE_REMOTE_VERIFYING);
    assert!(stored_payload["details"].is_object());
    assert!(stored_payload.get("stateDetails").is_none());

    // Receiver journal + accept/resume/reconcile/conflict matrix
    let jb = FederatedTransferJournal::open(&tmp.path().join("jb.sqlite3"), id_b).unwrap();
    let meta = TransferMetadata {
        transfer_id: &tid,
        source_fleet_id: "fleet-a",
        destination_fleet_id: "fleet-b",
        policy_id: "pol_1",
        backup_id: "bk_1",
        object_set_digest: &osd,
    };
    assert_eq!(
        jb.reconcile_transfer(&meta, now_ts).unwrap()["status"],
        "NOT_FOUND"
    );
    assert!(
        jb.accept_or_resume_transfer(
            &TransferMetadata {
                destination_fleet_id: "fleet-a",
                ..meta
            },
            now_ts
        )
        .is_err()
    );
    assert!(
        jb.accept_or_resume_transfer(
            &TransferMetadata {
                transfer_id: "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                ..meta
            },
            now_ts
        )
        .is_err()
    );

    let accepted = jb.accept_or_resume_transfer(&meta, now_ts).unwrap();
    assert_eq!(accepted["transferId"], tid);
    assert_eq!(accepted["identityDigest"], proposed["identityDigest"]);
    let resumed = jb.accept_or_resume_transfer(&meta, now_ts).unwrap();
    assert_eq!(resumed["transferId"], tid);

    let osd_other = typed_sha256_str(b"different-set");
    assert!(
        jb.accept_or_resume_transfer(
            &TransferMetadata {
                object_set_digest: &osd_other,
                ..meta
            },
            now_ts
        )
        .is_err()
    );
    assert_eq!(
        jb.reconcile_transfer(&meta, now_ts).unwrap()["status"],
        "RESUME"
    );

    advance_sequentially(&jb, &tid, STATE_SUCCEEDED, now_ts);
    assert_eq!(
        jb.reconcile_transfer(&meta, now_ts).unwrap()["status"],
        "SUCCEEDED"
    );
    assert!(
        jb.reconcile_transfer(
            &TransferMetadata {
                policy_id: "pol_other",
                ..meta
            },
            now_ts
        )
        .is_err()
    );

    // State regression on sender
    let cur = ja.get_transfer(&tid).unwrap().unwrap();
    let rev = cur["revision"].as_u64().unwrap();
    assert!(
        ja.advance_transfer(&tid, rev, STATE_PROPOSED, &json!({}), now_ts)
            .is_err()
    );
    let _ = (
        STATE_GRANT_VERIFIED,
        STATE_TRANSFERRING,
        STATE_REMOTE_COMMITTED,
        STATE_LOCAL_RECORDED,
    );
}

#[test]
fn trust_registry_challenges_readiness_grants_and_attestations() {
    let tmp = tempfile::tempdir().unwrap();
    let (now_ts, now_iso, nb, exp) = valid_timestamps();
    let (id_a, bundle_a, signer_a) = make_fleet("fleet-a", &nb, &exp, &now_iso);
    let (id_b, bundle_b, signer_b) = make_fleet("fleet-b", &nb, &exp, &now_iso);

    // Helpers
    let mut obj_map = Map::new();
    obj_map.insert("a".to_string(), json!(1));
    assert!(validate_exact_keys(&obj_map, &["a"], "ERR_EX").is_ok());
    assert!(validate_exact_keys(&obj_map, &["b"], "ERR_EX").is_err());
    assert!(validate_peer_metadata(&meta_sample("cn-a")).is_ok());
    assert!(validate_peer_metadata(&json!({"jurisdiction": "cn"})).is_err());

    let reg_a_path = tmp.path().join("trust-a.sqlite3");
    assert!(PeerTrustRegistry::open(&tmp.path().join("bad-trust.sqlite3"), json!({})).is_err());
    let reg_a = PeerTrustRegistry::open(&reg_a_path, id_a.clone()).unwrap();
    assert_eq!(reg_a.db_path(), reg_a_path);
    assert_eq!(reg_a.local_fleet_id(), "fleet-a");
    assert_eq!(reg_a.local_identity(), &id_a);
    assert!(PeerTrustRegistry::open(&reg_a_path, id_b.clone()).is_err());

    let reg_b = PeerTrustRegistry::open(&tmp.path().join("trust-b.sqlite3"), id_b.clone()).unwrap();

    // Self-pin forbidden
    assert!(
        reg_a
            .pin_peer_identity(&id_a, &meta_sample("cn-a"), "actor", "self", true, now_ts)
            .is_err()
    );

    // Pending peer rejects active lookup; active peer rejects conflicting identity for same fleet
    let (id_pending, _, _) = make_fleet("fleet-pending", &nb, &exp, &now_iso);
    let (id_b_conflict, _, _) = make_fleet("fleet-b", &nb, &exp, &now_iso);
    reg_a
        .pin_peer_identity(
            &id_pending,
            &meta_sample("cn-p"),
            "actor",
            "pin",
            false,
            now_ts,
        )
        .unwrap();
    assert!(reg_a.require_active_peer("fleet-pending").is_err());
    assert!(reg_a.get_peer("fleet-pending").unwrap().is_some());
    reg_a
        .pin_peer_identity(&id_b, &meta_sample("cn-b"), "actor", "act", true, now_ts)
        .unwrap();
    assert!(reg_a.require_active_peer("fleet-b").is_ok());
    assert!(
        reg_a
            .pin_peer_identity(
                &id_b_conflict,
                &meta_sample("cn-c"),
                "actor",
                "chg",
                true,
                now_ts
            )
            .is_err()
    );

    reg_b
        .pin_peer_identity(&id_a, &meta_sample("cn-a"), "actor", "act", true, now_ts)
        .unwrap();

    // Online signer acceptance & active window checks
    assert!(
        reg_a
            .accept_online_signer("fleet-a", &bundle_a["certificate"], "actor", now_ts)
            .is_err()
    );
    reg_a
        .accept_online_signer("fleet-b", &bundle_b["certificate"], "actor", now_ts)
        .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a["certificate"], "actor", now_ts)
        .unwrap();

    let cert_b_key_id = bundle_b["certificate"]["signerKeyId"].as_str().unwrap();
    assert!(
        reg_a
            .get_online_signer("fleet-b", cert_b_key_id)
            .unwrap()
            .is_some()
    );
    assert!(
        reg_a
            .require_active_signer(
                "fleet-b",
                cert_b_key_id,
                now_ts,
                deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
            )
            .is_ok()
    );
    assert!(
        reg_a
            .require_active_signer(
                "fleet-b",
                cert_b_key_id,
                now_ts + 999_999,
                deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
            )
            .is_err()
    );
    assert!(
        reg_a
            .require_local_signer(
                &signer_a,
                now_ts,
                0,
                deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
            )
            .is_ok()
    );
    assert!(
        reg_a
            .require_local_signer(
                &signer_b,
                now_ts,
                0,
                deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
            )
            .is_err()
    );

    // Challenges across purposes + replay + expiry
    assert!(
        reg_a
            .issue_challenge(&signer_a, "fleet-b", "UNKNOWN_PURPOSE", now_ts)
            .is_err()
    );
    for purp in [
        SESSION_PURPOSE_FEDERATED_DR,
        SESSION_PURPOSE_READINESS_EXCHANGE,
    ] {
        let ch = reg_a
            .issue_challenge(&signer_a, "fleet-b", purp, now_ts)
            .unwrap();
        let ndig = nonce_digest(ch["nonce"].as_str().unwrap(), "ERR_N").unwrap();
        assert!(
            reg_a
                .get_challenge(CHALLENGE_DIRECTION_OUTBOUND, &ndig)
                .unwrap()
                .is_some()
        );
    }

    let ch = reg_a
        .issue_challenge(&signer_a, "fleet-b", SESSION_PURPOSE_REMOTE_CUSTODY, now_ts)
        .unwrap();
    assert!(
        reg_b
            .respond_challenge(&json!({}), &signer_b, now_ts)
            .is_err()
    );
    let resp = reg_b.respond_challenge(&ch, &signer_b, now_ts).unwrap();
    let ch_ndig = nonce_digest(ch["nonce"].as_str().unwrap(), "ERR_N").unwrap();
    assert!(
        reg_b
            .get_challenge(CHALLENGE_DIRECTION_INBOUND, &ch_ndig)
            .unwrap()
            .is_some()
    );
    assert!(
        reg_a
            .verify_challenge_response(&ch, &resp, now_ts + 5000)
            .is_err()
    );
    let ch2 = reg_a
        .issue_challenge(&signer_a, "fleet-b", SESSION_PURPOSE_REMOTE_CUSTODY, now_ts)
        .unwrap();
    let resp2 = reg_b.respond_challenge(&ch2, &signer_b, now_ts).unwrap();
    assert!(
        reg_a
            .verify_challenge_response(&ch2, &resp2, now_ts)
            .is_ok()
    );
    // Replay rejected
    assert!(
        reg_a
            .verify_challenge_response(&ch2, &resp2, now_ts)
            .is_err()
    );

    // Readiness attestations + replay/expiry
    assert!(
        reg_b
            .issue_readiness_attestation(&signer_b, &json!({}), 1, now_ts)
            .is_err()
    );
    let r_att = reg_b
        .issue_readiness_attestation(&signer_b, &readiness_sample(), 1, now_ts)
        .unwrap();
    assert!(
        reg_a
            .verify_and_record_readiness_attestation(&r_att, "fleet-b", now_ts + 999)
            .is_err()
    );
    assert!(
        reg_a
            .verify_and_record_readiness_attestation(&r_att, "fleet-b", now_ts)
            .is_ok()
    );
    // Sequence replay rejected
    assert!(
        reg_a
            .verify_and_record_readiness_attestation(&r_att, "fleet-b", now_ts)
            .is_err()
    );

    // Ingress grant + verify + write authorization quota/prefix/conflict
    let osd = typed_sha256_str(b"grant-obj-set");
    let tid = derive_transfer_id("fleet-a", "fleet-b", "bk_1", &osd).unwrap();
    let ch_nonce = ch2["nonce"].as_str().unwrap();
    assert!(
        reg_b
            .issue_ingress_grant(
                &signer_b,
                "fleet-a",
                "unknown-nonce",
                &tid,
                "pol_1",
                "bk_1",
                &osd,
                "federation/pref-b/",
                1024,
                now_ts
            )
            .is_err()
    );
    let grant = reg_b
        .issue_ingress_grant(
            &signer_b,
            "fleet-a",
            ch_nonce,
            &tid,
            "pol_1",
            "bk_1",
            &osd,
            "federation/pref-b/",
            1024,
            now_ts,
        )
        .unwrap();
    let grant_id = grant["grantId"].as_str().unwrap();
    let grant_nonce_dig = nonce_digest(ch_nonce, "ERR_N").unwrap();
    assert!(reg_b.get_ingress_grant(grant_id).unwrap().is_some());
    assert!(
        reg_b
            .get_ingress_grant_by_session_nonce(&grant_nonce_dig)
            .unwrap()
            .is_some()
    );

    let expect = IngressGrantExpectation {
        source_fleet_id: "fleet-a",
        destination_fleet_id: "fleet-b",
        transfer_id: &tid,
        policy_id: "pol_1",
        backup_id: "bk_1",
        object_set_digest: &osd,
    };
    assert!(reg_a.verify_ingress_grant(&grant, &expect, now_ts).is_ok());
    assert!(
        reg_a
            .verify_ingress_grant(
                &grant,
                &IngressGrantExpectation {
                    policy_id: "pol_wrong",
                    ..expect
                },
                now_ts
            )
            .is_err()
    );

    // Authorize ingress write: bad write_id, bad prefix, quota exceeded, valid, idempotent, conflict
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "bad write", "federation/pref-b/a", 10, now_ts)
            .is_err()
    );
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "w-1", "wrong-pref/a", 10, now_ts)
            .is_err()
    );
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "w-2", "federation/pref-b/a", 2048, now_ts)
            .is_err()
    );
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "w-3", "federation/pref-b/obj1", 100, now_ts)
            .is_ok()
    );
    // Idempotent retry
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "w-3", "federation/pref-b/obj1", 100, now_ts)
            .is_ok()
    );
    // Conflicting reuse
    assert!(
        reg_b
            .authorize_ingress_write(grant_id, "w-3", "federation/pref-b/obj2", 100, now_ts)
            .is_err()
    );

    // Record replica & DR attestation direct checks
    assert!(
        reg_a
            .record_replica_attestation("fleet-b", &tid, 0, &json!({}), now_ts)
            .is_err()
    );
    assert!(
        reg_a
            .record_replica_attestation(
                "fleet-b",
                &tid,
                1,
                &json!({"signerKeyId": cert_b_key_id}),
                now_ts
            )
            .is_ok()
    );
    assert!(
        reg_a
            .get_replica_attestation("fleet-b", &tid)
            .unwrap()
            .is_some()
    );
    assert!(
        reg_a
            .record_dr_attestation("fleet-b", "rst-1", &tid, 0, &json!({}), now_ts)
            .is_err()
    );
    assert!(
        reg_a
            .record_dr_attestation(
                "fleet-b",
                "rst-1",
                &tid,
                1,
                &json!({"signerKeyId": cert_b_key_id}),
                now_ts
            )
            .is_ok()
    );
}

#[test]
fn receiver_declaration_streaming_assembly_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let (now_ts, now_iso, nb, exp) = valid_timestamps();
    let (id_a, bundle_a, signer_a) = make_fleet("fleet-a", &nb, &exp, &now_iso);
    let (id_b, bundle_b, signer_b) = make_fleet("fleet-b", &nb, &exp, &now_iso);

    let ja = FederatedTransferJournal::open(&tmp.path().join("ja.sqlite3"), id_a.clone()).unwrap();
    let jb = FederatedTransferJournal::open(&tmp.path().join("jb.sqlite3"), id_b.clone()).unwrap();
    let reg_b = PeerTrustRegistry::open(&tmp.path().join("tb.sqlite3"), id_b.clone()).unwrap();
    let reg_a = PeerTrustRegistry::open(&tmp.path().join("ta.sqlite3"), id_a.clone()).unwrap();

    reg_b
        .pin_peer_identity(&id_a, &meta_sample("cn-a"), "actor", "act", true, now_ts)
        .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a["certificate"], "actor", now_ts)
        .unwrap();
    reg_a
        .pin_peer_identity(&id_b, &meta_sample("cn-b"), "actor", "act", true, now_ts)
        .unwrap();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b["certificate"], "actor", now_ts)
        .unwrap();

    // Open identity conflict check
    assert!(
        FederatedReplicaReceiver::open(
            &tmp.path().join("recv-bad.sqlite3"),
            &tmp.path().join("staging"),
            ja,
            reg_b.clone()
        )
        .is_err()
    );

    let staging = tmp.path().join("staging");
    let recv = FederatedReplicaReceiver::open(
        &tmp.path().join("recv.sqlite3"),
        &staging,
        jb.clone(),
        reg_b.clone(),
    )
    .unwrap();
    assert_eq!(recv.staging_dir(), staging);
    assert_eq!(recv.transfer_journal().local_fleet_id(), "fleet-b");

    // normalize_failure_domain_metadata matrix
    assert!(normalize_failure_domain_metadata(&meta_sample("cn-b")).is_ok());
    assert!(normalize_failure_domain_metadata(&json!({"jurisdiction": "cn"})).is_err());

    let (control_bytes, payload_bytes, receipt, receipt_val, _commit, _commit_bytes) =
        build_synthetic_package(&now_iso, "pol_rx", "bk_rx_1");
    let control_digest = plain_sha256_hex(&control_bytes);
    let payload_digest = plain_sha256_hex(&payload_bytes);
    let fed_osd = format!("sha256:{}", receipt.object_set_digest);
    let tid = derive_transfer_id("fleet-a", "fleet-b", "bk_rx_1", &fed_osd).unwrap();

    jb.accept_or_resume_transfer(
        &TransferMetadata {
            transfer_id: &tid,
            source_fleet_id: "fleet-a",
            destination_fleet_id: "fleet-b",
            policy_id: "pol_rx",
            backup_id: "bk_rx_1",
            object_set_digest: &fed_osd,
        },
        now_ts,
    )
    .unwrap();

    let ch = reg_a
        .issue_challenge(&signer_a, "fleet-b", SESSION_PURPOSE_REMOTE_CUSTODY, now_ts)
        .unwrap();
    let _ = reg_b.respond_challenge(&ch, &signer_b, now_ts).unwrap();
    let grant = reg_b
        .issue_ingress_grant(
            &signer_b,
            "fleet-a",
            ch["nonce"].as_str().unwrap(),
            &tid,
            "pol_rx",
            "bk_rx_1",
            &fed_osd,
            &format!("federation/fleet-a/{tid}/"),
            1024 * 1024,
            now_ts,
        )
        .unwrap();

    // declare_object_set error matrix
    assert!(
        recv.declare_object_set(
            &grant,
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            &receipt_val,
            now_ts
        )
        .is_err()
    );
    for mutate in [
        json!({"schemaVersion": 3}),
        json!({"storageProtocol": "wrong"}),
        json!({"backupId": "wrong_bk"}),
        json!({"creationVerified": false}),
        json!({"objectSetDigest": plain_sha256_hex(b"wrong")}),
        json!({"controlObjectDigest": plain_sha256_hex(b"wrong-ctl")}),
        json!({"objects": []}),
        json!({"size": 999_999}),
        json!({"snapshotKind": ""}),
        json!({"chainDepth": true}),
    ] {
        let mut bad_r = receipt_val.clone();
        for (k, v) in mutate.as_object().unwrap() {
            bad_r.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        assert!(
            recv.declare_object_set(&grant, &tid, &bad_r, now_ts)
                .is_err(),
            "expected error for mutation {mutate}"
        );
    }

    // Valid declare + idempotent repeat
    let decl = recv
        .declare_object_set(&grant, &tid, &receipt_val, now_ts)
        .unwrap();
    assert_eq!(decl["backupId"], "bk_rx_1");
    assert!(
        recv.declare_object_set(&grant, &tid, &receipt_val, now_ts)
            .is_ok()
    );
    assert_eq!(recv.list_components(&tid).unwrap().len(), 2);
    assert!(!recv.component_path(&tid, &control_digest).unwrap().exists());

    // Incomplete assemble fails closed
    assert!(recv.assemble_verified_package(&tid).is_err());

    // Stream errors: invalid digest, wrong content bytes (digest mismatch), bad writeId
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            "bad-dig",
            "w-1",
            control_bytes.as_slice(),
            now_ts
        )
        .is_err()
    );
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            &control_digest,
            "w-ctl",
            b"wrong-bytes".as_slice(),
            now_ts
        )
        .is_err()
    );
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            &control_digest,
            "w bad",
            control_bytes.as_slice(),
            now_ts
        )
        .is_err()
    );

    // Valid streaming of both components + assemble_verified_package
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            &control_digest,
            "w-ctl",
            control_bytes.as_slice(),
            now_ts
        )
        .is_ok()
    );
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            &control_digest,
            "w-replay",
            control_bytes.as_slice(),
            now_ts
        )
        .is_err()
    );
    assert!(
        recv.receive_component_reader(
            &grant,
            &tid,
            &payload_digest,
            "w-pay",
            payload_bytes.as_slice(),
            now_ts
        )
        .is_ok()
    );
    assert!(
        recv.component_path(&tid, &control_digest)
            .unwrap()
            .is_file()
    );

    let pkg = recv.assemble_verified_package(&tid).unwrap();
    assert_eq!(pkg.backup_id, "bk_rx_1");
    assert_eq!(pkg.components.len(), 2);

    // commit_federated_replica validation errors (empty/untrimmed owner)
    assert!(commit_federated_replica(&recv, &tid, "tgt-1", "   ", now_ts, tmp.path()).is_err());
    assert!(
        commit_federated_replica(&recv, &tid, "tgt-1", " inst-b ", now_ts, tmp.path()).is_err()
    );
    // issue_replica_attestation sequence 0 and missing transfer error checks
    let commit_out = ReplicaCommitOutput {
        transfer_id: tid.clone(),
        target_id: "s3-b".to_string(),
        receipt: receipt_val,
        commit: serde_json::to_value(&_commit).unwrap(),
        receipt_bytes: receipt.canonical_bytes().unwrap(),
        commit_bytes: _commit_bytes,
        fencing_token: 1,
        converged: true,
        reconciled: true,
    };
    let missing_out = ReplicaCommitOutput {
        transfer_id: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        ..commit_out.clone()
    };
    let fd = normalize_failure_domain_metadata(&meta_sample("cn-b")).unwrap();
    assert!(
        issue_replica_attestation(&signer_b, &reg_b, &jb, &commit_out, &fd, 0, now_ts).is_err()
    );
    assert!(
        issue_replica_attestation(&signer_b, &reg_b, &jb, &missing_out, &fd, 1, now_ts).is_err()
    );
    assert!(issue_replica_attestation(&signer_b, &reg_b, &jb, &commit_out, &fd, 1, now_ts).is_ok());
}

#[test]
fn custody_durability_ledger_and_dr_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let (now_ts, now_iso, nb, exp) = valid_timestamps();
    let (id_a, bundle_a, _signer_a) = make_fleet("fleet-a", &nb, &exp, &now_iso);
    let (id_b, bundle_b, signer_b) = make_fleet("fleet-b", &nb, &exp, &now_iso);
    let (rec_secret, rec_recipient) = ephemeral_identity();

    // RecoveryIdentityVault
    let vault = RecoveryIdentityVault::default();
    assert!(vault.get("prov", "ref1").is_none());
    vault.store("prov", "ref1", Zeroizing::new(b"secret".to_vec()));
    assert_eq!(vault.get("prov", "ref1").unwrap().as_slice(), b"secret");

    // Custody capability registry
    let reg_b = PeerTrustRegistry::open(&tmp.path().join("tb.sqlite3"), id_b.clone()).unwrap();
    reg_b
        .pin_peer_identity(&id_a, &meta_sample("cn-a"), "actor", "act", true, now_ts)
        .unwrap();
    let custody_path = tmp.path().join("custody.sqlite3");
    let creg = FederationCustodyCapabilityRegistry::open(&custody_path, id_b.clone()).unwrap();
    assert!(FederationCustodyCapabilityRegistry::open(&custody_path, id_a.clone()).is_err());

    // Cold custody forbids recovery_identity; bad keys fail
    let rec_bytes = Zeroizing::new(rec_secret.as_bytes().to_vec());
    assert!(
        creg.configure_peer_from_node(
            &reg_b,
            "fleet-b",
            &json!({"peerFleetId": "fleet-a", "mode": COLD_CUSTODY, "actor": "op"}),
            Some(&rec_bytes),
            now_ts
        )
        .is_err()
    );
    assert!(
        creg.configure_peer_from_node(
            &reg_b,
            "fleet-b",
            &json!({"peerFleetId": "fleet-a", "mode": COLD_CUSTODY, "actor": "op"}),
            None,
            now_ts
        )
        .is_ok()
    );
    assert!(creg.open_recovery_identity(&reg_b, "fleet-a").is_err());

    // Recovery capable checks
    assert!(
        creg.configure_peer_from_node(
            &reg_b,
            "fleet-b",
            &json!({
                "peerFleetId": "fleet-a",
                "mode": RECOVERY_CAPABLE,
                "actor": "op",
                "ageRecipient": rec_recipient,
            }),
            None,
            now_ts
        )
        .is_err()
    );
    let (_other_sec, other_rec) = ephemeral_identity();
    assert!(
        creg.configure_peer_from_node(
            &reg_b,
            "fleet-b",
            &json!({
                "peerFleetId": "fleet-a",
                "mode": RECOVERY_CAPABLE,
                "actor": "op",
                "ageRecipient": other_rec,
            }),
            Some(&rec_bytes),
            now_ts
        )
        .is_err()
    );
    assert!(
        creg.configure_peer_from_node(
            &reg_b,
            "fleet-b",
            &json!({
                "peerFleetId": "fleet-a",
                "mode": RECOVERY_CAPABLE,
                "actor": "op",
                "ageRecipient": rec_recipient,
            }),
            Some(&rec_bytes),
            now_ts
        )
        .is_ok()
    );
    assert_eq!(
        creg.open_recovery_identity(&reg_b, "fleet-a")
            .unwrap()
            .as_slice(),
        rec_bytes.as_slice()
    );

    // Durability ledger + replica & DR attestation error paths
    let ja = FederatedTransferJournal::open(&tmp.path().join("ja.sqlite3"), id_a.clone()).unwrap();
    let jb = FederatedTransferJournal::open(&tmp.path().join("jb.sqlite3"), id_b.clone()).unwrap();
    let reg_a = PeerTrustRegistry::open(&tmp.path().join("ta.sqlite3"), id_a.clone()).unwrap();
    reg_a
        .pin_peer_identity(&id_b, &meta_sample("cn-b"), "actor", "act", true, now_ts)
        .unwrap();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b["certificate"], "actor", now_ts)
        .unwrap();
    reg_b
        .accept_online_signer("fleet-a", &bundle_a["certificate"], "actor", now_ts)
        .unwrap();

    let dur_path = tmp.path().join("durability.sqlite3");
    let ledger = FederatedDurabilityLedger::open(&dur_path, id_a.clone()).unwrap();
    assert_eq!(ledger.local_fleet_id(), "fleet-a");
    assert!(FederatedDurabilityLedger::open(&dur_path, id_b.clone()).is_err());

    let (control_bytes, payload_bytes, receipt, receipt_val, commit, _commit_bytes) =
        build_synthetic_package(&now_iso, "pol_dur", "bk_dur_1");
    let _ = (control_bytes, payload_bytes);
    let fed_osd = format!("sha256:{}", receipt.object_set_digest);
    let proposed = ja
        .propose_transfer(
            "fleet-a", "fleet-b", "pol_dur", "bk_dur_1", &fed_osd, now_ts,
        )
        .unwrap();
    let tid = proposed["transferId"].as_str().unwrap().to_string();

    assert!(
        ledger
            .record_verified_copy(&reg_a, &ja, &tid, now_ts)
            .is_err()
    );
    advance_sequentially(&ja, &tid, STATE_REMOTE_VERIFYING, now_ts);

    jb.accept_or_resume_transfer(
        &TransferMetadata {
            transfer_id: &tid,
            source_fleet_id: "fleet-a",
            destination_fleet_id: "fleet-b",
            policy_id: "pol_dur",
            backup_id: "bk_dur_1",
            object_set_digest: &fed_osd,
        },
        now_ts,
    )
    .unwrap();
    advance_sequentially(&jb, &tid, STATE_REMOTE_COMMITTED, now_ts);

    let tid_hex = tid.strip_prefix("sha256:").unwrap();
    let mut remote_receipt = receipt.clone();
    remote_receipt.run_id = format!("fed-replica-{tid_hex}");
    remote_receipt.schedule_slot = format!("federation/replica/{tid}");
    remote_receipt.validate().unwrap();
    let remote_receipt_bytes = remote_receipt.canonical_bytes().unwrap();
    let remote_receipt_val: Value = serde_json::from_slice(&remote_receipt_bytes).unwrap();
    let mut remote_commit = commit.clone();
    remote_commit.run_id = remote_receipt.run_id.clone();
    remote_commit.schedule_slot = remote_receipt.schedule_slot.clone();
    remote_commit.slot_digest = slot_digest(&remote_receipt.schedule_slot);
    remote_commit.receipt_digest = remote_receipt.digest().unwrap();
    remote_commit.commit_hash = String::new();
    remote_commit.commit_hash = remote_commit.compute_hash().unwrap();
    remote_commit
        .validate_against_receipt(&remote_receipt, &remote_receipt_bytes)
        .unwrap();
    let remote_commit_bytes = remote_commit.canonical_bytes().unwrap();

    let commit_out = ReplicaCommitOutput {
        transfer_id: tid.clone(),
        target_id: "s3-b".to_string(),
        receipt: remote_receipt_val,
        commit: serde_json::to_value(&remote_commit).unwrap(),
        receipt_bytes: remote_receipt_bytes,
        commit_bytes: remote_commit_bytes.clone(),
        fencing_token: 1,
        converged: true,
        reconciled: true,
    };
    let fd = normalize_failure_domain_metadata(&meta_sample("cn-b")).unwrap();
    let rep_att =
        issue_replica_attestation(&signer_b, &reg_b, &jb, &commit_out, &fd, 1, now_ts).unwrap();

    // Tampered attestation fails
    let mut bad_att = rep_att.clone();
    bad_att
        .as_object_mut()
        .unwrap()
        .insert("sequence".to_string(), json!(99));
    assert!(
        verify_and_record_replica_attestation(
            &bad_att,
            &reg_a,
            &ja,
            &receipt_val,
            &commit_out.receipt_bytes,
            &remote_commit_bytes,
            now_ts
        )
        .is_err()
    );

    // Valid verification + durability ledger recording!
    assert!(
        verify_and_record_replica_attestation(
            &rep_att,
            &reg_a,
            &ja,
            &receipt_val,
            &commit_out.receipt_bytes,
            &remote_commit_bytes,
            now_ts
        )
        .is_ok()
    );
    let recorded = ledger
        .record_verified_copy(&reg_a, &ja, &tid, now_ts)
        .unwrap();
    assert_eq!(recorded["transferId"], tid);
    assert_eq!(recorded["destinationFleetId"], "fleet-b");

    // DR drill + DR attestation error paths
    let recv = FederatedReplicaReceiver::open(
        &tmp.path().join("recv-dr.sqlite3"),
        &tmp.path().join("staging-dr"),
        jb,
        reg_b.clone(),
    )
    .unwrap();
    assert!(
        run_federated_dr_drill(
            &signer_b,
            &recv,
            &reg_b,
            &creg,
            &FederatedDrDrillContext {
                replica_attestation: &rep_att,
                transfer_id: &tid,
                remote_target_id: "s3-b",
                sequence: 0,
                workspace_root: tmp.path(),
            },
        )
        .is_err()
    );
    assert!(
        run_federated_dr_drill(
            &signer_b,
            &recv,
            &reg_b,
            &creg,
            &FederatedDrDrillContext {
                replica_attestation: &rep_att,
                transfer_id: "bad-tid",
                remote_target_id: "s3-b",
                sequence: 1,
                workspace_root: tmp.path(),
            },
        )
        .is_err()
    );
    assert!(verify_and_record_dr_drill_attestation(&json!([]), &reg_a, &ja, now_ts).is_err());
    assert!(
        verify_and_record_dr_drill_attestation(
            &json!({"transferId": tid, "cleanupCompleted": false}),
            &reg_a,
            &ja,
            now_ts
        )
        .is_err()
    );
}

#[test]
fn node_state_and_load_config_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let (now_ts, now_iso, nb, exp) = valid_timestamps();
    let (id_a, bundle_a, signer_a) = make_fleet("fleet-a", &nb, &exp, &now_iso);
    let (id_b, bundle_b, _signer_b) = make_fleet("fleet-b", &nb, &exp, &now_iso);

    // FederationNodeState operations & conflicts
    let st_path = tmp.path().join("node_state.sqlite3");
    assert!(FederationNodeState::open(&tmp.path().join("bad_st.sqlite3"), json!({})).is_err());
    let st = FederationNodeState::open(&st_path, id_a.clone()).unwrap();
    assert_eq!(st.db_path(), st_path);
    assert!(FederationNodeState::open(&st_path, id_b.clone()).is_err());

    assert!(st.next_sequence("", now_ts).is_err());
    assert_eq!(st.next_sequence("readiness", now_ts).unwrap(), 1);
    assert_eq!(st.next_sequence("readiness", now_ts).unwrap(), 2);

    assert!(st.put_effect("   ", json!({"x": 1}), now_ts).is_err());
    assert!(st.put_effect("eff-1", json!([1]), now_ts).is_err());
    assert!(st.get_effect("eff-1").unwrap().is_none());
    st.put_effect("eff-1", json!({"ok": true}), now_ts).unwrap();
    assert!(st.get_effect("eff-1").unwrap().is_some());
    // Idempotent repeat works; conflicting payload fails
    st.put_effect("eff-1", json!({"ok": true}), now_ts).unwrap();
    assert!(
        st.put_effect("eff-1", json!({"ok": false}), now_ts)
            .is_err()
    );

    // load_federation_node error cases
    assert!(
        load_federation_node(&tmp.path().join("missing.json"), TEST_SIGNER_PASS, None).is_err()
    );
    let bad_json_cfg = tmp.path().join("bad-json.config.json");
    std::fs::write(&bad_json_cfg, b"{bad").unwrap();
    assert!(load_federation_node(&bad_json_cfg, TEST_SIGNER_PASS, None).is_err());

    let wrong_schema_cfg = tmp.path().join("wrong-schema.config.json");
    std::fs::write(&wrong_schema_cfg, br#"{"schema":"wrong"}"#).unwrap();
    assert!(load_federation_node(&wrong_schema_cfg, TEST_SIGNER_PASS, None).is_err());

    // Valid node construction + API error paths
    let node_dir = tmp.path().join("node-a");
    std::fs::create_dir_all(&node_dir).unwrap();
    std::fs::write(
        node_dir.join("identity.json"),
        serde_json::to_vec_pretty(&id_a).unwrap(),
    )
    .unwrap();
    std::fs::write(
        node_dir.join("signer.bundle.json"),
        serde_json::to_vec_pretty(&bundle_a).unwrap(),
    )
    .unwrap();
    let reg_a =
        PeerTrustRegistry::open(&node_dir.join("peer_trust.sqlite3"), id_a.clone()).unwrap();
    reg_a
        .pin_peer_identity(&id_b, &meta_sample("cn-b"), "actor", "pin", true, now_ts)
        .unwrap();
    reg_a
        .accept_online_signer("fleet-b", &bundle_b["certificate"], "actor", now_ts)
        .unwrap();
    let cfg_path = node_dir.join("node.config.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_vec_pretty(&json!({
            "schema": NODE_CONFIG_SCHEMA,
            "fleetId": "fleet-a",
            "publicIdentityPath": "identity.json",
            "signerBundlePath": "signer.bundle.json",
            "peerRegistryPath": "peer_trust.sqlite3",
            "transferJournalPath": "transfer_journal.sqlite3",
            "receiverDbPath": "receiver.sqlite3",
            "stagingDir": "staging",
            "durabilityDbPath": "durability.sqlite3",
            "custodyDbPath": "custody.sqlite3",
            "nodeStateDbPath": "node_state.sqlite3",
            "remoteTargetId": "s3-a",
            "failureDomainMetadata": meta_sample("cn-a"),
            "readiness": readiness_sample(),
            "maxIngressBytes": 64 * 1024 * 1024,
            "ownerInstanceId": "inst-a",
            "custody": {
                "peerFleetId": "fleet-b",
                "mode": "COLD_CUSTODY",
                "actor": "unit-test",
            },
        }))
        .unwrap(),
    )
    .unwrap();

    // Wrong passphrase -> error
    assert!(load_federation_node(&cfg_path, b"wrong-pass", None).is_err());

    let _env = EnvGuard::set(&[
        (
            "DEEPSEEK_INFRA_ROOT",
            tmp.path().to_string_lossy().into_owned(),
        ),
        ("DEEPSEEK_RUNTIME_MODE", "python_disabled".to_string()),
        ("AWS_ACCESS_KEY_ID", "test-ak".to_string()),
        ("AWS_SECRET_ACCESS_KEY", "test-sk".to_string()),
    ]);

    // Missing remote target fails closed
    let missing_err = match load_federation_node(&cfg_path, TEST_SIGNER_PASS, None) {
        Ok(_) => panic!("expected target unavailable error"),
        Err(err) => err,
    };
    assert_eq!(missing_err.code, "FEDERATION_REPLICA_TARGET_UNAVAILABLE");

    // Non-S3 (filesystem) target fails closed with PROVIDER_TARGET_REQUIRED
    let fs_cfg_path = node_dir.join("node-fs.config.json");
    let fs_raw: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    let mut fs_obj = fs_raw.as_object().unwrap().clone();
    fs_obj.insert("remoteTargetId".to_string(), json!("managed-local"));
    std::fs::write(&fs_cfg_path, serde_json::to_vec_pretty(&fs_obj).unwrap()).unwrap();
    let fs_err = match load_federation_node(&fs_cfg_path, TEST_SIGNER_PASS, None) {
        Ok(_) => panic!("expected provider target required error"),
        Err(err) => err,
    };
    assert_eq!(fs_err.code, "FEDERATION_REPLICA_PROVIDER_TARGET_REQUIRED");

    // Register S3 target record for valid load
    let tgt_dir = tmp.path().join(".backup-targets");
    std::fs::create_dir_all(&tgt_dir).unwrap();
    std::fs::write(
        tgt_dir.join("s3-a.json"),
        serde_json::to_vec_pretty(&json!({
            "targetId": "s3-a",
            "kind": "s3",
            "bucket": "fed-bucket",
            "prefix": "pref-a",
            "endpointUrl": "http://127.0.0.1:9",
            "region": "us-east-1",
            "failureDomain": "az-pref-a",
            "quotaBytes": 100_000_000_i64,
        }))
        .unwrap(),
    )
    .unwrap();

    let node = load_federation_node(&cfg_path, TEST_SIGNER_PASS, None).unwrap();
    assert_eq!(node.health()["fleetId"], "fleet-a");
    assert!(node.issue_readiness().is_ok());

    // Direct error calls across FederationNode methods
    assert!(node.issue_challenge(&json!({})).is_err());
    assert!(node.respond_challenge(&json!({})).is_err());
    assert!(node.verify_challenge(&json!({})).is_err());
    assert!(node.verify_readiness(&json!({})).is_err());
    assert!(node.propose_transfer(&json!({})).is_err());
    assert!(node.verify_ingress_grant(&json!({})).is_err());
    assert!(node.mark_remote_verifying("bad-tid", &json!({})).is_err());
    assert!(node.issue_ingress_grant(&json!({})).is_err());
    assert!(node.declare_replica("bad-tid", &json!({})).is_err());
    assert!(
        node.expected_component_size("bad-tid", "bad-dig", "bad-gid")
            .is_err()
    );
    assert!(
        node.receive_component_reader("bad-tid", "bad-dig", "bad-gid", "w1", b"x".as_slice())
            .is_err()
    );
    assert!(node.reconcile_transfer("bad-tid", "bad-gid").is_err());
    assert!(node.commit_replica("bad-tid", &json!({})).is_err());
    assert!(
        node.verify_replica_attestation("bad-tid", &json!({}))
            .is_err()
    );
    assert!(node.run_dr_drill("bad-tid", &json!({})).is_err());
    assert!(node.verify_dr_attestation("bad-tid", &json!({})).is_err());

    // FederationNode::new identity mismatch check
    let jb =
        FederatedTransferJournal::open(&tmp.path().join("jb-m.sqlite3"), id_b.clone()).unwrap();
    let jb_mismatch =
        FederatedTransferJournal::open(&tmp.path().join("jb-m2.sqlite3"), id_b.clone()).unwrap();
    let recv_bad = FederatedReplicaReceiver::open(
        &tmp.path().join("rb-m.sqlite3"),
        &tmp.path().join("st-m"),
        jb,
        PeerTrustRegistry::open(&tmp.path().join("tb-m.sqlite3"), id_b.clone()).unwrap(),
    )
    .unwrap();
    assert!(
        FederationNode::new(
            id_a.clone(),
            signer_a,
            reg_a,
            jb_mismatch,
            recv_bad,
            FederatedDurabilityLedger::open(&tmp.path().join("dm.sqlite3"), id_a).unwrap(),
            FederationCustodyCapabilityRegistry::open(&tmp.path().join("cm.sqlite3"), id_b)
                .unwrap(),
            st,
            "s3-a",
            meta_sample("cn-a"),
            readiness_sample(),
            1024,
            "inst-a",
            tmp.path().to_path_buf(),
        )
        .is_err()
    );
}

#[test]
fn online_signer_rotation_and_revocation_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let now_ts = now.timestamp();
    let nb = (now - ChronoDuration::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let exp = (now + ChronoDuration::hours(2))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();

    let (root_a, _bundle_a) =
        create_fleet_root_and_signer_material("fleet-a", TEST_SIGNER_PASS, 1, &nb, &exp).unwrap();
    let (root_b, bundle_b1) =
        create_fleet_root_and_signer_material("fleet-b", TEST_SIGNER_PASS, 1, &nb, &exp).unwrap();
    let bundle_b2 = root_b
        .issue_online_signer_bundle(TEST_SIGNER_PASS, 2, &nb, &exp)
        .unwrap();

    let reg = PeerTrustRegistry::open(&tmp.path().join("trust.sqlite3"), root_a.identity().clone())
        .unwrap();
    reg.pin_peer_identity(
        root_b.identity(),
        &meta_sample("cn-b"),
        "unit-actor",
        "pin-peer",
        true,
        now_ts,
    )
    .unwrap();

    let key_b1 = bundle_b1["certificate"]["signerKeyId"].as_str().unwrap();
    let key_b2 = bundle_b2["certificate"]["signerKeyId"].as_str().unwrap();

    reg.accept_online_signer("fleet-b", &bundle_b1["certificate"], "unit-actor", now_ts)
        .unwrap();
    reg.accept_online_signer("fleet-b", &bundle_b2["certificate"], "unit-actor", now_ts)
        .unwrap();

    // Missing signer revocation fails closed
    assert_eq!(
        reg.revoke_online_signer(
            "fleet-b",
            "fed-signer-000000000000000000000000",
            "unit-actor",
            "missing",
            now_ts,
        )
        .unwrap_err()
        .code,
        "FEDERATION_SIGNER_NOT_ACCEPTED"
    );

    let revoked = reg
        .revoke_online_signer(
            "fleet-b",
            key_b1,
            "unit-actor",
            "credential-rotation",
            now_ts,
        )
        .unwrap();
    assert_eq!(revoked["active"], false);
    assert_eq!(revoked["revocationReason"], "credential-rotation");
    // Idempotent second revoke returns the existing record cleanly
    let revoked_again = reg
        .revoke_online_signer("fleet-b", key_b1, "unit-actor", "second", now_ts)
        .unwrap();
    assert_eq!(revoked_again, revoked);

    // Revoked seq 1 refuses require_active_signer and re-acceptance
    assert_eq!(
        reg.require_active_signer(
            "fleet-b",
            key_b1,
            now_ts,
            deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
        )
        .unwrap_err()
        .code,
        "FEDERATION_SIGNER_REVOKED"
    );
    assert_eq!(
        reg.accept_online_signer("fleet-b", &bundle_b1["certificate"], "unit-actor", now_ts)
            .unwrap_err()
            .code,
        "FEDERATION_SIGNER_REVOKED"
    );
    // Sequence replay with another key at seq 1 fails closed
    assert_eq!(
        reg.accept_online_signer(
            "fleet-b",
            &root_b
                .issue_online_signer_bundle(TEST_SIGNER_PASS, 1, &nb, &exp)
                .unwrap()["certificate"],
            "unit-actor",
            now_ts,
        )
        .unwrap_err()
        .code,
        "FEDERATION_SIGNER_SEQUENCE_REPLAY"
    );

    // Rotated seq 2 stays active
    let active = reg
        .require_active_signer(
            "fleet-b",
            key_b2,
            now_ts,
            deepseek_federation::PURPOSE_REPLICA_ATTESTATION,
        )
        .unwrap();
    assert_eq!(active["active"], true);
    assert_eq!(active["certificateSequence"], 2);
}

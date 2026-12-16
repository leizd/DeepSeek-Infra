//! Fleet & Signed Federation Topology + Out-of-Band Peer Pairing HTTP routes.
//!
//! - `GET /api/workspace/federation/topology`
//! - `POST /api/workspace/federation/peers`
//! - `POST /api/workspace/federation/peers/:fleet_id/transition`
//!
//! Enforces ADR-0048 invariants:
//! - Zero TOFU: pinning a peer requires an explicit `expectedRootFingerprint` and
//!   operator-supplied `failureDomainMetadata`.
//! - Strict trust state machine: `PENDING -> VERIFIED -> ACTIVE -> SUSPENDED -> REVOKED`.
//! - Private keys (Ed25519 root/signer, Age recovery identities) never enter HTTP
//!   payloads or responses; any secret-bearing key is rejected fail-closed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Json as JsonBody, Path as AxumPath};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use deepseek_policy::tool_policy::utc_isoformat_seconds;
use deepseek_policy::workspace_schema::{read_json_file, write_json_atomic};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const WRITE_NOT_OWNED: &str = "NATIVE_FEDERATION_WRITE_NOT_OWNED";
const FORBIDDEN_SECRET_FRAGMENTS: [&str; 8] = [
    "privatekey",
    "secret",
    "passphrase",
    "ageidentity",
    "token",
    "credential",
    "password",
    "authorityprivate",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureDomainMetadata {
    pub provider: String,
    pub region: String,
    pub jurisdiction: String,
    pub site_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FederationPeerRecord {
    pub fleet_id: String,
    pub display_name: String,
    pub endpoint: String,
    pub expected_root_fingerprint: String,
    pub state: String,
    pub custody_mode: String,
    pub failure_domain_metadata: FailureDomainMetadata,
    pub pinned_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_transition_reason: Option<String>,
    pub revision: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinPeerRequest {
    pub fleet_id: String,
    #[serde(default)]
    pub display_name: String,
    pub endpoint: String,
    #[serde(default)]
    pub expected_root_fingerprint: String,
    #[serde(default = "default_custody_mode")]
    pub custody_mode: String,
    pub failure_domain_metadata: Option<FailureDomainMetadata>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerTransitionRequest {
    pub action: String,
    #[serde(default)]
    pub observed_root_fingerprint: String,
    #[serde(default)]
    pub reason: String,
}

fn default_custody_mode() -> String {
    "COLD_CUSTODY".to_string()
}

pub fn router() -> Router {
    Router::new()
        .route("/api/workspace/federation/topology", get(api_topology))
        .route("/api/workspace/federation/peers", post(api_pin_peer))
        .route(
            "/api/workspace/federation/peers/:fleet_id/transition",
            post(api_transition_peer),
        )
}

fn now_iso() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    utc_isoformat_seconds(seconds)
}

fn federation_dir(root: &Path) -> PathBuf {
    root.join(".federation")
}

fn peers_file(root: &Path) -> PathBuf {
    federation_dir(root).join("peers.json")
}

fn public_identity_file(root: &Path) -> PathBuf {
    federation_dir(root).join("public-identity.json")
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "code": code,
            "error": message,
        })),
    )
        .into_response()
}

fn contains_forbidden_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            let normalized: String = key
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|c| c.to_ascii_lowercase())
                .collect();
            FORBIDDEN_SECRET_FRAGMENTS
                .iter()
                .any(|fragment| normalized.contains(fragment))
                || contains_forbidden_secret_key(child)
        }),
        Value::Array(items) => items.iter().any(contains_forbidden_secret_key),
        _ => false,
    }
}

fn valid_fleet_id(value: &str) -> bool {
    let trimmed = value.trim();
    (2..=64).contains(&trimmed.len())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn normalize_fingerprint(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .trim_start_matches("sha256:")
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if (16..=128).contains(&cleaned.len()) && cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(cleaned)
    } else {
        None
    }
}

fn valid_endpoint(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

fn load_peers_readonly(root: &Path) -> Vec<FederationPeerRecord> {
    let path = peers_file(root);
    if !path.is_file() {
        return Vec::new();
    }
    let raw = read_json_file(&path, json!({}));
    raw.get("peers")
        .and_then(|v| serde_json::from_value::<Vec<FederationPeerRecord>>(v.clone()).ok())
        .unwrap_or_default()
}

fn load_local_identity_readonly(root: &Path) -> Value {
    let path = public_identity_file(root);
    if path.is_file() {
        let raw = read_json_file(&path, json!({}));
        if !contains_forbidden_secret_key(&raw) {
            let fleet_id = raw
                .get("fleetId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("local");
            let root_fp = raw
                .get("rootFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            let custody_mode = raw
                .get("custodyMode")
                .and_then(Value::as_str)
                .unwrap_or("COLD_CUSTODY");
            return json!({
                "fleetId": fleet_id,
                "configured": !root_fp.is_empty(),
                "rootFingerprint": root_fp,
                "custodyMode": custody_mode,
                "failureDomain": raw.get("failureDomainMetadata").cloned().unwrap_or_else(|| json!({
                    "provider": "local",
                    "region": "local",
                    "jurisdiction": "local",
                    "siteClass": "primary"
                })),
                "keyCustody": "rust_ed25519_isolated"
            });
        }
    }
    json!({
        "fleetId": "local",
        "configured": false,
        "rootFingerprint": "",
        "custodyMode": "COLD_CUSTODY",
        "failureDomain": {
            "provider": "local",
            "region": "local",
            "jurisdiction": "local",
            "siteClass": "primary"
        },
        "keyCustody": "rust_ed25519_isolated"
    })
}

pub fn build_topology_payload(root: &Path) -> Value {
    let local_node = load_local_identity_readonly(root);
    let local_fleet_id = local_node
        .get("fleetId")
        .and_then(Value::as_str)
        .unwrap_or("local");
    let peers = load_peers_readonly(root);

    let mut domains: BTreeSet<String> = BTreeSet::new();
    for peer in &peers {
        if peer.state == "ACTIVE" {
            domains.insert(format!(
                "{}:{}",
                peer.failure_domain_metadata.provider, peer.failure_domain_metadata.region
            ));
        }
    }
    let domain_list: Vec<String> = domains.into_iter().collect();
    let active_count = peers.iter().filter(|p| p.state == "ACTIVE").count();
    let recovery_capable_count = peers
        .iter()
        .filter(|p| p.state == "ACTIVE" && p.custody_mode == "RECOVERY_CAPABLE")
        .count();
    let readiness = if recovery_capable_count > 0 {
        "RECOVERY_READY"
    } else if active_count > 0 {
        "CUSTODY_ONLY"
    } else {
        "LOCAL_ONLY"
    };

    let wire_snapshot = crate::resilience_federation_routes::build_federation_snapshot(
        local_fleet_id,
        None,
        &domain_list,
        None,
        "unknown",
        readiness,
        None,
    )
    .unwrap_or_else(|_| json!({"status": "UNKNOWN", "fleetId": local_fleet_id}));

    let edges: Vec<Value> = peers
        .iter()
        .map(|peer| {
            json!({
                "id": format!("fed:{local_fleet_id}->{}", peer.fleet_id),
                "source": local_fleet_id,
                "target": peer.fleet_id,
                "state": peer.state,
                "custodyMode": peer.custody_mode,
                "verified": matches!(peer.state.as_str(), "VERIFIED" | "ACTIVE" | "SUSPENDED"),
                "failureDomain": format!(
                    "{}/{}",
                    peer.failure_domain_metadata.provider,
                    peer.failure_domain_metadata.region
                ),
            })
        })
        .collect();

    json!({
        "ok": true,
        "schemaVersion": "federation-topology-v1",
        "generatedAt": now_iso(),
        "localNode": local_node,
        "peers": peers,
        "edges": edges,
        "wireSnapshot": wire_snapshot,
        "summary": {
            "totalPeers": peers.len(),
            "activePeers": active_count,
            "verifiedPeers": peers.iter().filter(|p| p.state == "VERIFIED").count(),
            "pendingPeers": peers.iter().filter(|p| p.state == "PENDING").count(),
            "suspendedPeers": peers.iter().filter(|p| p.state == "SUSPENDED").count(),
            "revokedPeers": peers.iter().filter(|p| p.state == "REVOKED").count(),
            "recoveryCapablePeers": recovery_capable_count,
            "distinctFailureDomains": domain_list.len(),
            "readiness": readiness,
        },
        "securityPosture": {
            "tofuDisabled": true,
            "privateKeysExposed": false,
            "keyCustody": "rust_only",
            "allowedTransitions": [
                "PENDING->VERIFIED",
                "VERIFIED->ACTIVE",
                "ACTIVE->SUSPENDED",
                "SUSPENDED->ACTIVE",
                "*->REVOKED"
            ]
        }
    })
}

async fn api_topology() -> Response {
    let root = crate::data_routes::workspace_root();
    Json(build_topology_payload(&root)).into_response()
}

pub type FederationOpError = (StatusCode, &'static str, &'static str);

pub fn pin_peer_in_root(
    root: &Path,
    raw_payload: &Value,
) -> Result<FederationPeerRecord, FederationOpError> {
    if contains_forbidden_secret_key(raw_payload) {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_SECRET_REJECTED",
            "Private keys, passphrases, and credentials must never be submitted to federation pairing APIs",
        ));
    }
    let req: PinPeerRequest = serde_json::from_value(raw_payload.clone()).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "FEDERATION_PEER_PAYLOAD_INVALID",
            "Invalid federation peer payload",
        )
    })?;
    let fleet_id = req.fleet_id.trim().to_string();
    if !valid_fleet_id(&fleet_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_FLEET_ID_INVALID",
            "fleetId must be 2..64 ASCII alphanumeric, '-', '_', or '.' characters",
        ));
    }
    let Some(fingerprint) = normalize_fingerprint(&req.expected_root_fingerprint) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_PEER_ROOT_PIN_REQUIRED",
            "Explicit expectedRootFingerprint (hex, >=16 chars) is mandatory; TOFU is forbidden",
        ));
    };
    if !valid_endpoint(&req.endpoint) {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_ENDPOINT_INVALID",
            "endpoint must be a valid http(s) URL without embedded credentials",
        ));
    }
    let custody_mode = req.custody_mode.trim().to_ascii_uppercase();
    if !matches!(custody_mode.as_str(), "COLD_CUSTODY" | "RECOVERY_CAPABLE") {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_CUSTODY_MODE_INVALID",
            "custodyMode must be COLD_CUSTODY or RECOVERY_CAPABLE",
        ));
    }
    let Some(fd) = req.failure_domain_metadata else {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_FAILURE_DOMAIN_REQUIRED",
            "failureDomainMetadata (provider, region, jurisdiction, siteClass) is required",
        ));
    };
    if fd.provider.trim().is_empty()
        || fd.region.trim().is_empty()
        || fd.jurisdiction.trim().is_empty()
        || fd.site_class.trim().is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_FAILURE_DOMAIN_REQUIRED",
            "All failureDomainMetadata fields must be non-empty",
        ));
    }

    let mut peers = load_peers_readonly(root);
    if let Some(existing) = peers.iter().find(|p| p.fleet_id == fleet_id) {
        if existing.expected_root_fingerprint != fingerprint {
            return Err((
                StatusCode::CONFLICT,
                "FEDERATION_FLEET_IDENTITY_COLLISION",
                "Fleet ID is already pinned to a different root fingerprint",
            ));
        }
        return Ok(existing.clone());
    }

    let timestamp = now_iso();
    let display_name = if req.display_name.trim().is_empty() {
        fleet_id.clone()
    } else {
        req.display_name.trim().chars().take(80).collect()
    };
    let record = FederationPeerRecord {
        fleet_id,
        display_name,
        endpoint: req.endpoint.trim().to_string(),
        expected_root_fingerprint: fingerprint,
        state: "PENDING".to_string(),
        custody_mode,
        failure_domain_metadata: FailureDomainMetadata {
            provider: fd.provider.trim().to_string(),
            region: fd.region.trim().to_string(),
            jurisdiction: fd.jurisdiction.trim().to_string(),
            site_class: fd.site_class.trim().to_string(),
        },
        pinned_at: timestamp.clone(),
        updated_at: timestamp,
        verified_at: None,
        last_transition_reason: Some("Pinned out-of-band root fingerprint".to_string()),
        revision: 1,
    };
    peers.push(record.clone());
    let persisted = json!({
        "schemaVersion": "federation-peer-registry-v1",
        "updatedAt": record.updated_at,
        "peers": peers,
    });
    write_json_atomic(root, &peers_file(root), &persisted).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "FEDERATION_PERSIST_FAILED",
            "Failed to persist federation peer registry",
        )
    })?;
    Ok(record)
}

pub fn transition_peer_in_root(
    root: &Path,
    fleet_id: &str,
    raw_payload: &Value,
) -> Result<FederationPeerRecord, FederationOpError> {
    if contains_forbidden_secret_key(raw_payload) {
        return Err((
            StatusCode::BAD_REQUEST,
            "FEDERATION_SECRET_REJECTED",
            "Private keys, passphrases, and credentials must never be submitted",
        ));
    }
    let req: PeerTransitionRequest = serde_json::from_value(raw_payload.clone()).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "FEDERATION_TRANSITION_INVALID",
            "Invalid transition request payload",
        )
    })?;
    let action = req.action.trim().to_ascii_lowercase();
    let mut peers = load_peers_readonly(root);
    let Some(peer) = peers.iter_mut().find(|p| p.fleet_id == fleet_id.trim()) else {
        return Err((
            StatusCode::NOT_FOUND,
            "FEDERATION_PEER_NOT_FOUND",
            "Federation peer not found",
        ));
    };

    let timestamp = now_iso();
    let next_state = match (peer.state.as_str(), action.as_str()) {
        ("PENDING", "verify") => {
            let Some(observed) = normalize_fingerprint(&req.observed_root_fingerprint) else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "FEDERATION_FINGERPRINT_REQUIRED",
                    "observedRootFingerprint is required to verify a pending peer",
                ));
            };
            if observed != peer.expected_root_fingerprint {
                return Err((
                    StatusCode::CONFLICT,
                    "FEDERATION_FINGERPRINT_MISMATCH",
                    "Observed root fingerprint does not match the pinned root fingerprint",
                ));
            }
            peer.verified_at = Some(timestamp.clone());
            "VERIFIED"
        }
        ("VERIFIED", "activate") => "ACTIVE",
        ("ACTIVE" | "VERIFIED", "suspend") => "SUSPENDED",
        ("SUSPENDED", "resume") => "ACTIVE",
        (current, "revoke") if current != "REVOKED" => "REVOKED",
        _ => {
            return Err((
                StatusCode::CONFLICT,
                "FEDERATION_INVALID_TRANSITION",
                "Requested state transition is not permitted by ADR-0048 PeerTrustRegistry",
            ));
        }
    };

    peer.state = next_state.to_string();
    peer.updated_at = timestamp.clone();
    peer.revision = peer.revision.saturating_add(1);
    let reason = req.reason.trim();
    peer.last_transition_reason = Some(if reason.is_empty() {
        format!("Operator executed {action}")
    } else {
        reason.chars().take(200).collect()
    });
    let updated_peer = peer.clone();

    let persisted = json!({
        "schemaVersion": "federation-peer-registry-v1",
        "updatedAt": timestamp,
        "peers": peers,
    });
    write_json_atomic(root, &peers_file(root), &persisted).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "FEDERATION_PERSIST_FAILED",
            "Failed to persist federation peer transition",
        )
    })?;
    Ok(updated_peer)
}

async fn api_pin_peer(body: Option<JsonBody<Value>>) -> Response {
    if !crate::python_is_de_authorised() {
        return error_response(
            StatusCode::CONFLICT,
            WRITE_NOT_OWNED,
            "Federation peer mutations require DEEPSEEK_RUNTIME_MODE=python_disabled",
        );
    }
    let payload = match body {
        Some(JsonBody(value)) => value,
        None => json!({}),
    };
    let root = crate::data_routes::workspace_root();
    match pin_peer_in_root(&root, &payload) {
        Ok(peer) => Json(json!({
            "ok": true,
            "peer": peer,
            "topology": build_topology_payload(&root),
        }))
        .into_response(),
        Err((status, code, message)) => error_response(status, code, message),
    }
}

async fn api_transition_peer(
    AxumPath(fleet_id): AxumPath<String>,
    body: Option<JsonBody<Value>>,
) -> Response {
    if !crate::python_is_de_authorised() {
        return error_response(
            StatusCode::CONFLICT,
            WRITE_NOT_OWNED,
            "Federation peer mutations require DEEPSEEK_RUNTIME_MODE=python_disabled",
        );
    }
    let payload = match body {
        Some(JsonBody(value)) => value,
        None => json!({}),
    };
    let root = crate::data_routes::workspace_root();
    match transition_peer_in_root(&root, &fleet_id, &payload) {
        Ok(peer) => Json(json!({
            "ok": true,
            "peer": peer,
            "topology": build_topology_payload(&root),
        }))
        .into_response(),
        Err((status, code, message)) => error_response(status, code, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_no_tofu_collision_and_adr0048_state_machine() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Missing fingerprint -> FEDERATION_PEER_ROOT_PIN_REQUIRED
        let missing = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-eu-west",
                "endpoint": "https://eu.example.com:8443",
                "failureDomainMetadata": {
                    "provider": "hetzner",
                    "region": "eu-central",
                    "jurisdiction": "EU",
                    "siteClass": "offsite"
                }
            }),
        );
        assert_eq!(missing.unwrap_err().1, "FEDERATION_PEER_ROOT_PIN_REQUIRED");

        // Secret key rejection
        let secret = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-eu-west",
                "endpoint": "https://eu.example.com:8443",
                "expectedRootFingerprint": "aaaa1111aaaa1111aaaa1111aaaa1111",
                "privateKey": true
            }),
        );
        assert_eq!(secret.unwrap_err().1, "FEDERATION_SECRET_REJECTED");

        // Valid pin
        let pinned = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-eu-west",
                "displayName": "EU Offsite Vault",
                "endpoint": "https://eu.example.com:8443",
                "expectedRootFingerprint": "aaaa1111aaaa1111aaaa1111aaaa1111",
                "custodyMode": "RECOVERY_CAPABLE",
                "failureDomainMetadata": {
                    "provider": "hetzner",
                    "region": "eu-central",
                    "jurisdiction": "EU",
                    "siteClass": "offsite"
                }
            }),
        )
        .unwrap();
        assert_eq!(pinned.state, "PENDING");

        // Identity collision
        let collision = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-eu-west",
                "endpoint": "https://eu.example.com:8443",
                "expectedRootFingerprint": "bbbb2222bbbb2222bbbb2222bbbb2222",
                "failureDomainMetadata": {
                    "provider": "hetzner",
                    "region": "eu-central",
                    "jurisdiction": "EU",
                    "siteClass": "offsite"
                }
            }),
        );
        assert_eq!(
            collision.unwrap_err().1,
            "FEDERATION_FLEET_IDENTITY_COLLISION"
        );

        // Cannot activate before verify
        let bad = transition_peer_in_root(root, "fleet-eu-west", &json!({"action": "activate"}));
        assert_eq!(bad.unwrap_err().1, "FEDERATION_INVALID_TRANSITION");

        // Mismatched verify fails closed
        let mismatch = transition_peer_in_root(
            root,
            "fleet-eu-west",
            &json!({"action": "verify", "observedRootFingerprint": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
        );
        assert_eq!(mismatch.unwrap_err().1, "FEDERATION_FINGERPRINT_MISMATCH");

        // Verify -> Activate -> Topology reflects RECOVERY_READY
        let verified = transition_peer_in_root(
            root,
            "fleet-eu-west",
            &json!({"action": "verify", "observedRootFingerprint": "aaaa1111aaaa1111aaaa1111aaaa1111"}),
        )
        .unwrap();
        assert_eq!(verified.state, "VERIFIED");

        let active =
            transition_peer_in_root(root, "fleet-eu-west", &json!({"action": "activate"})).unwrap();
        assert_eq!(active.state, "ACTIVE");

        let topology = build_topology_payload(root);
        assert_eq!(topology["summary"]["activePeers"], 1);
        assert_eq!(topology["summary"]["readiness"], "RECOVERY_READY");

        // Idempotent re-pin with matching fingerprint returns existing record
        let same = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-eu-west",
                "endpoint": "https://eu.example.com:8443",
                "expectedRootFingerprint": "sha256:AAAA:1111:AAAA:1111:AAAA:1111:AAAA:1111",
                "custodyMode": "RECOVERY_CAPABLE",
                "failureDomainMetadata": {
                    "provider": "hetzner",
                    "region": "eu-central",
                    "jurisdiction": "EU",
                    "siteClass": "offsite"
                }
            }),
        )
        .unwrap();
        assert_eq!(same.state, "ACTIVE");

        // Suspend -> Resume -> Revoke lifecycle + terminal revocation refusal
        let suspended = transition_peer_in_root(
            root,
            "fleet-eu-west",
            &json!({"action": "suspend", "reason": "Scheduled maintenance"}),
        )
        .unwrap();
        assert_eq!(suspended.state, "SUSPENDED");
        assert_eq!(
            suspended.last_transition_reason.as_deref(),
            Some("Scheduled maintenance")
        );

        let resumed =
            transition_peer_in_root(root, "fleet-eu-west", &json!({"action": "resume"})).unwrap();
        assert_eq!(resumed.state, "ACTIVE");

        let revoked =
            transition_peer_in_root(root, "fleet-eu-west", &json!({"action": "revoke"})).unwrap();
        assert_eq!(revoked.state, "REVOKED");

        let double_revoke =
            transition_peer_in_root(root, "fleet-eu-west", &json!({"action": "revoke"}));
        assert_eq!(
            double_revoke.unwrap_err().1,
            "FEDERATION_INVALID_TRANSITION"
        );
    }

    #[test]
    fn validates_inputs_local_identity_and_custody_only_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Empty workspace is LOCAL_ONLY and does not create .federation/
        let empty = build_topology_payload(root);
        assert_eq!(empty["summary"]["readiness"], "LOCAL_ONLY");
        assert!(!root.join(".federation").exists());

        // Configured public-identity.json is loaded without exposing secrets
        std::fs::create_dir_all(root.join(".federation")).unwrap();
        std::fs::write(
            root.join(".federation/public-identity.json"),
            json!({
                "fleetId": "fleet-home-primary",
                "rootFingerprint": "cccc3333cccc3333cccc3333cccc3333",
                "custodyMode": "RECOVERY_CAPABLE"
            })
            .to_string(),
        )
        .unwrap();
        let with_id = build_topology_payload(root);
        assert_eq!(with_id["localNode"]["fleetId"], "fleet-home-primary");
        assert_eq!(with_id["localNode"]["configured"], true);

        // Input validation matrix
        assert_eq!(
            pin_peer_in_root(root, &json!("not-an-object"))
                .unwrap_err()
                .1,
            "FEDERATION_PEER_PAYLOAD_INVALID"
        );
        assert_eq!(
            pin_peer_in_root(
                root,
                &json!({"fleetId": "x", "endpoint": "https://a.example.com", "expectedRootFingerprint": "aaaa1111aaaa1111"})
            )
            .unwrap_err()
            .1,
            "FEDERATION_FLEET_ID_INVALID"
        );
        assert_eq!(
            pin_peer_in_root(
                root,
                &json!({"fleetId": "fleet-ap", "endpoint": "ftp://bad.example.com", "expectedRootFingerprint": "aaaa1111aaaa1111"})
            )
            .unwrap_err()
            .1,
            "FEDERATION_ENDPOINT_INVALID"
        );
        assert_eq!(
            pin_peer_in_root(
                root,
                &json!({
                    "fleetId": "fleet-ap",
                    "endpoint": "https://ap.example.com",
                    "expectedRootFingerprint": "aaaa1111aaaa1111",
                    "custodyMode": "INVALID"
                })
            )
            .unwrap_err()
            .1,
            "FEDERATION_CUSTODY_MODE_INVALID"
        );
        assert_eq!(
            pin_peer_in_root(
                root,
                &json!({
                    "fleetId": "fleet-ap",
                    "endpoint": "https://ap.example.com",
                    "expectedRootFingerprint": "aaaa1111aaaa1111",
                    "custodyMode": "COLD_CUSTODY"
                })
            )
            .unwrap_err()
            .1,
            "FEDERATION_FAILURE_DOMAIN_REQUIRED"
        );
        assert_eq!(
            pin_peer_in_root(
                root,
                &json!({
                    "fleetId": "fleet-ap",
                    "endpoint": "https://ap.example.com",
                    "expectedRootFingerprint": "aaaa1111aaaa1111",
                    "custodyMode": "COLD_CUSTODY",
                    "failureDomainMetadata": {"provider": "aws", "region": "", "jurisdiction": "SG", "siteClass": "cold"}
                })
            )
            .unwrap_err()
            .1,
            "FEDERATION_FAILURE_DOMAIN_REQUIRED"
        );

        // Transition error matrix
        assert_eq!(
            transition_peer_in_root(
                root,
                "fleet-missing",
                &json!({"nested": [{"passphrase": true}]})
            )
            .unwrap_err()
            .1,
            "FEDERATION_SECRET_REJECTED"
        );
        assert_eq!(
            transition_peer_in_root(root, "fleet-missing", &json!({}))
                .unwrap_err()
                .1,
            "FEDERATION_TRANSITION_INVALID"
        );
        assert_eq!(
            transition_peer_in_root(root, "fleet-missing", &json!({"action": "revoke"}))
                .unwrap_err()
                .1,
            "FEDERATION_PEER_NOT_FOUND"
        );

        // COLD_CUSTODY active peer yields CUSTODY_ONLY readiness
        let cold = pin_peer_in_root(
            root,
            &json!({
                "fleetId": "fleet-cold-1",
                "endpoint": "https://cold.example.com",
                "expectedRootFingerprint": "dddd4444dddd4444",
                "failureDomainMetadata": {"provider": "aws", "region": "ap-southeast-1", "jurisdiction": "SG", "siteClass": "cold"}
            }),
        )
        .unwrap();
        assert_eq!(cold.display_name, "fleet-cold-1");
        assert_eq!(
            transition_peer_in_root(root, "fleet-cold-1", &json!({"action": "verify"}))
                .unwrap_err()
                .1,
            "FEDERATION_FINGERPRINT_REQUIRED"
        );
        transition_peer_in_root(
            root,
            "fleet-cold-1",
            &json!({"action": "verify", "observedRootFingerprint": "dddd4444dddd4444"}),
        )
        .unwrap();
        transition_peer_in_root(root, "fleet-cold-1", &json!({"action": "activate"})).unwrap();
        let topo = build_topology_payload(root);
        assert_eq!(topo["summary"]["readiness"], "CUSTODY_ONLY");
    }
}

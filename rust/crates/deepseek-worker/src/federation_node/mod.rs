//! Native Rust Federation Node runtime replacing the Python federation node
//! service (`federation_app.py`, `web/federation_app.py`, `federation_node.py`,
//! `federation_peer_trust.py`, `federation_transfer_journal.py`,
//! `federation_replica_receiver.py`, `federated_replica_commit.py`,
//! `federated_replica_attestation.py`, `federation_custody_capability.py`,
//! `federated_durability.py`, `federated_dr_drill.py`).
//!
//! All Ed25519 signing keys and recovery identities stay in Rust process memory
//! only (`zeroize::Zeroizing`). Persistence uses local SQLite registries and the
//! S3/MinIO production `TargetStore` (`ReceiptV4` + `CommitV4`).

pub mod custody_dr;
pub mod http;
pub mod journal;
pub mod node;
pub mod receiver;
pub mod trust;

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use deepseek_federation::canonical::{
    assert_secret_free, canonical_bytes, is_failure_domain, is_plain_sha256, is_typed_sha256,
    parse_timestamp, sha256_hex, typed_sha256, validate_control_id, validate_fleet_id,
};
use deepseek_federation::{AttestationError, FederationIdentityError};
use deepseek_policy::app_error::AppError;
use deepseek_policy::backup_retention::chrono::{DateTime, Utc};
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use rusqlite::Connection;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub use node::{FederationNode, FederationNodeConfig, load_federation_node};

pub const NODE_HEALTH_SCHEMA: &str = "federation-node-health-v1";
pub const NODE_EFFECT_SCHEMA: &str = "federation-node-effect-v1";
pub const NODE_STATE_IDENTITY_SCHEMA: &str = "federation-node-state-identity-v1";
pub const NODE_CONFIG_SCHEMA: &str = "federation-node-config-v1";

#[derive(Debug, Clone)]
pub struct FederationNodeError {
    pub code: String,
    pub message: String,
    pub status_override: Option<u16>,
}

impl FederationNodeError {
    pub fn new(code: impl Into<String>) -> Self {
        let code = code.into();
        Self {
            message: code.clone(),
            code,
            status_override: None,
        }
    }

    pub fn with_message(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status_override: None,
        }
    }

    pub fn with_status(code: impl Into<String>, status: u16) -> Self {
        let code = code.into();
        Self {
            message: code.clone(),
            code,
            status_override: Some(status),
        }
    }

    pub fn http_status(&self) -> u16 {
        if let Some(status) = self.status_override {
            return status;
        }
        domain_http_status(&self.code)
    }
}

impl fmt::Display for FederationNodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FederationNodeError {}

impl From<AttestationError> for FederationNodeError {
    fn from(err: AttestationError) -> Self {
        Self::new(err.code())
    }
}

impl From<FederationIdentityError> for FederationNodeError {
    fn from(err: FederationIdentityError) -> Self {
        Self::new(err.code())
    }
}

pub fn domain_http_status(code: &str) -> u16 {
    if code == "FEDERATION_OPERATOR_AUTH_REQUIRED" {
        return 401;
    }
    if matches!(
        code,
        "FEDERATION_OPERATOR_LOOPBACK_REQUIRED"
            | "FEDERATION_PEER_REVOKED"
            | "FEDERATION_PEER_NOT_ACTIVE"
    ) {
        return 403;
    }
    if code.ends_with("_NOT_FOUND") {
        return 404;
    }
    if code.ends_with("_TOO_LARGE") || code == "FEDERATION_COMPONENT_TOO_LARGE" {
        return 413;
    }
    409
}

pub fn app_error_to_domain(err: &AppError, fallback_code: &str) -> FederationNodeError {
    if is_upper_domain_code(&err.code) {
        FederationNodeError::with_message(err.code.clone(), err.message.clone())
    } else {
        FederationNodeError::with_message(fallback_code, err.message.clone())
    }
}

pub fn is_upper_domain_code(code: &str) -> bool {
    !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

pub fn canonical_json(value: &Value, err_code: &str) -> Result<String, FederationNodeError> {
    let bytes = canonical_bytes(value).map_err(|_| FederationNodeError::new(err_code))?;
    String::from_utf8(bytes).map_err(|_| FederationNodeError::new(err_code))
}

pub fn canonical_digest(value: &Value, err_code: &str) -> Result<String, FederationNodeError> {
    let text = canonical_json(value, err_code)?;
    Ok(typed_sha256(text.as_bytes()))
}

pub fn canonical_bytes_for_digest(
    value: &Value,
    err_code: &str,
) -> Result<Vec<u8>, FederationNodeError> {
    canonical_bytes(value).map_err(|_| FederationNodeError::new(err_code))
}

pub fn plain_sha256_hex(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

pub fn typed_sha256_str(bytes: &[u8]) -> String {
    typed_sha256(bytes)
}

pub fn check_secret_free(value: &Value, err_code: &str) -> Result<(), FederationNodeError> {
    assert_secret_free(value).map_err(|_| FederationNodeError::new(err_code))
}

pub fn validate_fleet(value: Option<&Value>, code: &str) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| validate_fleet_id(s))
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(s.to_string())
}

pub fn validate_control(value: Option<&Value>, code: &str) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| validate_control_id(s))
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(s.to_string())
}

pub fn validate_typed_digest(
    value: Option<&Value>,
    code: &str,
) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| is_typed_sha256(s))
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(s.to_string())
}

pub fn validate_plain_digest(
    value: Option<&Value>,
    code: &str,
) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| is_plain_sha256(s))
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(s.to_string())
}

pub fn validate_failure_domain_str(
    value: Option<&Value>,
    code: &str,
) -> Result<String, FederationNodeError> {
    let s = value
        .and_then(Value::as_str)
        .filter(|s| is_failure_domain(s))
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(s.to_string())
}

pub fn validate_signer_key_id(
    value: Option<&Value>,
    code: &str,
) -> Result<String, FederationNodeError> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(FederationNodeError::new(code));
    };
    let Some(suffix) = s.strip_prefix("fed-signer-") else {
        return Err(FederationNodeError::new(code));
    };
    if suffix.len() == 24
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(s.to_string())
    } else {
        Err(FederationNodeError::new(code))
    }
}

pub fn validate_audit_text(
    value: Option<&Value>,
    code: &str,
) -> Result<String, FederationNodeError> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(FederationNodeError::new(code));
    };
    if s.is_empty()
        || s != s.trim()
        || s.chars().count() > 256
        || s.chars().any(|c| c < '\u{20}' || c == '\u{7f}')
    {
        return Err(FederationNodeError::new(code));
    }
    Ok(s.to_string())
}

pub fn positive_u64(value: Option<&Value>, code: &str) -> Result<u64, FederationNodeError> {
    let Some(val) = value else {
        return Err(FederationNodeError::new(code));
    };
    if val.is_boolean() {
        return Err(FederationNodeError::new(code));
    }
    match val.as_u64() {
        Some(n) if n > 0 => Ok(n),
        _ => Err(FederationNodeError::new(code)),
    }
}

pub fn exact_object<'a>(
    value: &'a Value,
    required: &[&str],
    code: &str,
) -> Result<&'a Map<String, Value>, FederationNodeError> {
    let map = value
        .as_object()
        .ok_or_else(|| FederationNodeError::new(code))?;
    if map.len() != required.len() {
        return Err(FederationNodeError::new(code));
    }
    let expected: HashSet<&str> = required.iter().copied().collect();
    if !map.keys().all(|k| expected.contains(k.as_str())) {
        return Err(FederationNodeError::new(code));
    }
    Ok(map)
}

pub fn require_object<'a>(
    value: &'a Value,
    code: &str,
) -> Result<&'a Map<String, Value>, FederationNodeError> {
    value
        .as_object()
        .ok_or_else(|| FederationNodeError::new(code))
}

pub fn parse_utc_ts(value: Option<&Value>, code: &str) -> Result<i64, FederationNodeError> {
    value
        .and_then(Value::as_str)
        .and_then(parse_timestamp)
        .ok_or_else(|| FederationNodeError::new(code))
}

pub fn format_utc_ts(epoch_seconds: i64, code: &str) -> Result<String, FederationNodeError> {
    let dt = DateTime::<Utc>::from_timestamp(epoch_seconds, 0)
        .ok_or_else(|| FederationNodeError::new(code))?;
    Ok(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

pub fn now_utc_ts() -> i64 {
    Utc::now().timestamp()
}

pub fn now_utc_iso() -> Result<String, FederationNodeError> {
    format_utc_ts(now_utc_ts(), "FEDERATION_NODE_TIME_INVALID")
}

pub fn decode_base64_strict(
    raw: Option<&Value>,
    code: &str,
) -> Result<Vec<u8>, FederationNodeError> {
    let text = raw
        .and_then(Value::as_str)
        .ok_or_else(|| FederationNodeError::new(code))?;
    STANDARD
        .decode(text.as_bytes())
        .map_err(|_| FederationNodeError::new(code))
}

pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn random_hex_32() -> Result<String, FederationNodeError> {
    SystemEntropy
        .new_file_id()
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_ENTROPY_FAILED"))
}

pub fn random_nonce_urlsafe_32() -> Result<String, FederationNodeError> {
    let h1 = random_hex_32()?;
    let h2 = random_hex_32()?;
    let hex_all = format!("{h1}{h2}");
    let raw = decode_hex(&hex_all)
        .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_ENTROPY_FAILED"))?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn nonce_digest(nonce: &str, err_code: &str) -> Result<String, FederationNodeError> {
    if nonce.is_empty() || !nonce.is_ascii() {
        return Err(FederationNodeError::new(err_code));
    }
    Ok(format!(
        "sha256:{}",
        encode_hex(&Sha256::digest(nonce.as_bytes()))
    ))
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for idx in 0..max_len {
        let ab = *a.get(idx).unwrap_or(&0);
        let bb = *b.get(idx).unwrap_or(&0);
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

pub fn open_sqlite(db_path: &Path, err_code: &str) -> Result<Connection, FederationNodeError> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| FederationNodeError::with_message(err_code, e.to_string()))?;
    }
    let conn = Connection::open(db_path)
        .map_err(|e| FederationNodeError::with_message(err_code, e.to_string()))?;
    conn.busy_timeout(Duration::from_secs(30))
        .map_err(|e| FederationNodeError::with_message(err_code, e.to_string()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;",
    )
    .map_err(|e| FederationNodeError::with_message(err_code, e.to_string()))?;
    Ok(conn)
}

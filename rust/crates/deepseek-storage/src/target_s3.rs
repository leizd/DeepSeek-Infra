//! Backend-neutral S3-compatible object store adapter for backup targets.
//!
//! Mirrors Python `S3TargetStore` / `BackupTargetStore` semantics:
//! - Secret-free target descriptors (`bucket`, `prefix`, `region`, `endpointUrl`,
//!   `expectedBucketOwner`, `credentialProvider`) with explicit rejection of any
//!   embedded secret fields.
//! - Conditional writes (`If-None-Match: *` and `If-Match`), ranged reads,
//!   checksum verification (`x-amz-checksum-mode: ENABLED` + SHA-256 metadata),
//!   paginated `ListObjectsV2`, multipart uploads, bucket versioning detection,
//!   server-date observation, and `probe_capabilities`.
//! - Never affects `crate::s3::S3Transport`'s stricter worker authority contract.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const EMPTY_SHA256_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const SECRET_FIELD_NAMES: &[&str] = &[
    "accesskey",
    "accesskeyid",
    "secretaccesskey",
    "secret",
    "sessiontoken",
    "password",
    "access_key_id",
    "secret_access_key",
    "session_token",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityMode {
    StrongProviderChecksum,
    FullReadback,
}

impl IntegrityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StrongProviderChecksum => "strong-provider-checksum",
            Self::FullReadback => "full-readback",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetCapabilities {
    pub kind: String,
    pub conditional_create: bool,
    pub conditional_replace: bool,
    pub range_get: bool,
    pub multipart_upload: bool,
    pub multipart_checksum: bool,
    pub list_pagination: bool,
    pub delete: bool,
    pub server_date: bool,
    pub versioning: Option<bool>,
    pub integrity_mode: String,
    pub scheduled_backup_ready: bool,
}

impl Default for TargetCapabilities {
    fn default() -> Self {
        Self {
            kind: "s3".to_string(),
            conditional_create: true,
            conditional_replace: true,
            range_get: true,
            multipart_upload: true,
            multipart_checksum: true,
            list_pagination: true,
            delete: true,
            server_date: true,
            versioning: None,
            integrity_mode: IntegrityMode::FullReadback.as_str().to_string(),
            scheduled_backup_ready: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetObjectMeta {
    pub key: String,
    pub size: u64,
    pub etag: String,
    pub sha256: Option<String>,
    pub last_modified: Option<String>,
    pub version_id: Option<String>,
    pub provider_sha256: Option<String>,
    pub provider_checksum_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPutResult {
    pub key: String,
    pub etag: String,
    pub size: u64,
    pub created: bool,
    pub version_id: Option<String>,
    pub server_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetListPage {
    pub objects: Vec<TargetObjectMeta>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartPart {
    pub part_number: u32,
    pub etag: String,
    pub size: u64,
    pub checksum_sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TargetMultipartUpload {
    pub key: String,
    pub upload_id: String,
    pub checksum_sha256: String,
    pub parts: Vec<MultipartPart>,
    pub expected_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetS3ErrorKind {
    InvalidPayload,
    PreconditionFailed,
    Conflict,
    NotFound,
    Internal,
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct TargetS3Error {
    pub kind: TargetS3ErrorKind,
    pub status: u16,
    pub message: String,
}

impl TargetS3Error {
    fn invalid_payload(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::InvalidPayload,
            status: 400,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::Internal,
            status: 500,
            message: message.into(),
        }
    }

    fn precondition(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::PreconditionFailed,
            status: 412,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::Conflict,
            status: 409,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::NotFound,
            status: 404,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: TargetS3ErrorKind::Unavailable,
            status: 503,
            message: message.into(),
        }
    }
}

impl fmt::Display for TargetS3Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for TargetS3Error {}

#[derive(Clone)]
pub struct ResolvedCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for ResolvedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResolvedCredentials([redacted])")
    }
}

#[derive(Debug, Clone)]
pub struct TargetS3Config {
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub endpoint_origin: String,
    pub endpoint_base_path: String,
    pub virtual_hosted: bool,
    pub allow_http_loopback: bool,
    pub expected_bucket_owner: Option<String>,
    pub credential_provider_type: String,
    pub credential_profile: Option<String>,
}

impl TargetS3Config {
    pub fn from_record(record: &Value) -> Result<Self, TargetS3Error> {
        assert_no_secrets_value(record, "target registry")?;
        let bucket = record
            .get("bucket")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if bucket.is_empty() {
            return Err(TargetS3Error::invalid_payload("S3 bucket is required"));
        }
        let prefix = record
            .get("prefix")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('/')
            .to_string();

        let provider_val = record.get("credentialProvider").and_then(Value::as_object);
        if let Some(prov) = provider_val {
            assert_no_secrets_object(prov, "credentialProvider")?;
        }
        let provider_type = provider_val
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("aws-default-chain")
            .trim()
            .to_string();
        if !matches!(
            provider_type.as_str(),
            "aws-default-chain"
                | "aws-profile"
                | "environment"
                | "instance-role"
                | "workload-identity"
        ) {
            return Err(TargetS3Error::invalid_payload(format!(
                "unsupported credential provider type: {provider_type}"
            )));
        }
        let profile = provider_val
            .and_then(|p| p.get("profile"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let record_region = record
            .get("region")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let region = resolve_region(record_region, profile.as_deref());

        let endpoint_raw = record
            .get("endpointUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| non_empty_env("AWS_ENDPOINT_URL_S3"))
            .or_else(|| non_empty_env("AWS_ENDPOINT_URL"));

        let (endpoint_origin, endpoint_base_path, virtual_hosted, allow_http_loopback) =
            match endpoint_raw {
                Some(raw) => {
                    let parsed = Url::parse(&raw).map_err(|_| {
                        TargetS3Error::invalid_payload("S3 endpointUrl is not a valid URL")
                    })?;
                    if !parsed.username().is_empty() || parsed.password().is_some() {
                        return Err(TargetS3Error::invalid_payload(
                            "cloud credentials must not be stored in target registry",
                        ));
                    }
                    if parsed.query().is_some() || parsed.fragment().is_some() {
                        return Err(TargetS3Error::invalid_payload(
                            "S3 endpointUrl must not include query or fragment",
                        ));
                    }
                    let scheme = parsed.scheme();
                    if scheme != "https" && scheme != "http" {
                        return Err(TargetS3Error::invalid_payload(
                            "S3 endpointUrl scheme must be http or https",
                        ));
                    }
                    let is_loopback = parsed.host_str().map(is_loopback_host).unwrap_or(false);
                    if scheme == "http" && !is_loopback && !allow_insecure_endpoint_env() {
                        return Err(TargetS3Error::invalid_payload(
                            "S3 endpointUrl must use https unless targeting loopback",
                        ));
                    }
                    let origin = parsed.origin().ascii_serialization();
                    let base_path = parsed.path().trim_matches('/').to_string();
                    (origin, base_path, false, scheme == "http")
                }
                None => (
                    format!("https://s3.{region}.amazonaws.com"),
                    String::new(),
                    false,
                    false,
                ),
            };

        let expected_bucket_owner = record
            .get("expectedBucketOwner")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        Ok(Self {
            bucket,
            prefix,
            region,
            endpoint_origin,
            endpoint_base_path,
            virtual_hosted,
            allow_http_loopback,
            expected_bucket_owner,
            credential_provider_type: provider_type,
            credential_profile: profile,
        })
    }
}

pub struct TargetS3Store {
    config: TargetS3Config,
    credentials: Option<ResolvedCredentials>,
    client: Client,
    caps: RwLock<TargetCapabilities>,
}

impl fmt::Debug for TargetS3Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TargetS3Store")
            .field("bucket", &self.config.bucket)
            .field("prefix", &self.config.prefix)
            .field("region", &self.config.region)
            .finish()
    }
}

impl TargetS3Store {
    pub fn open_from_record(record: &Value) -> Result<Arc<Self>, TargetS3Error> {
        Self::open_from_record_with_credentials(record, None)
    }

    pub fn open_from_record_with_credentials(
        record: &Value,
        explicit_credentials: Option<ResolvedCredentials>,
    ) -> Result<Arc<Self>, TargetS3Error> {
        let config = TargetS3Config::from_record(record)?;
        let creds = match explicit_credentials {
            Some(c) => Some(c),
            None => resolve_credentials_opt(
                &config.credential_provider_type,
                config.credential_profile.as_deref(),
            ),
        };
        let client = Client::builder()
            .https_only(!config.allow_http_loopback)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| {
                TargetS3Error::unavailable("blocked-target-unavailable: S3 HTTP client init failed")
            })?;

        let mut caps = TargetCapabilities::default();
        if let Some(last) = record.get("lastProbe").and_then(Value::as_object) {
            let results = last.get("results").and_then(Value::as_object);
            let last_caps = last.get("capabilities").and_then(Value::as_object);
            let single_ok = results
                .and_then(|r| r.get("single-provider-sha256"))
                .and_then(Value::as_str)
                == Some("PASS");
            let mp_ok = results
                .and_then(|r| r.get("multipart-provider-sha256"))
                .and_then(Value::as_str)
                == Some("PASS");
            let mode_strong = last_caps
                .and_then(|c| c.get("integrityMode"))
                .and_then(Value::as_str)
                == Some(IntegrityMode::StrongProviderChecksum.as_str());
            if single_ok && mp_ok && mode_strong {
                caps.integrity_mode = IntegrityMode::StrongProviderChecksum.as_str().to_string();
            }
            if let Some(ver) = last_caps
                .and_then(|c| c.get("versioning"))
                .and_then(Value::as_bool)
            {
                caps.versioning = Some(ver);
            }
        }

        Ok(Arc::new(Self {
            config,
            credentials: creds,
            client,
            caps: RwLock::new(caps),
        }))
    }

    pub fn capabilities(&self) -> TargetCapabilities {
        self.caps.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_integrity_mode(&self, mode: IntegrityMode) {
        if let Ok(mut guard) = self.caps.write() {
            guard.integrity_mode = mode.as_str().to_string();
        }
    }

    fn require_credentials(&self) -> Result<&ResolvedCredentials, TargetS3Error> {
        self.credentials.as_ref().ok_or_else(|| {
            TargetS3Error::unavailable(
                "blocked-target-unavailable: credential error (NoCredentials)",
            )
        })
    }

    fn full_key(&self, key: &str) -> Result<String, TargetS3Error> {
        let trimmed = key.trim_start_matches('/');
        if trimmed.split('/').any(|seg| seg == "..") {
            return Err(TargetS3Error::invalid_payload("invalid object key"));
        }
        if self.config.prefix.is_empty() {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("{}/{trimmed}", self.config.prefix))
        }
    }

    fn strip_prefix(&self, full_key: &str) -> String {
        if self.config.prefix.is_empty() {
            return full_key.to_string();
        }
        let prefix_slash = format!("{}/", self.config.prefix);
        if let Some(rest) = full_key.strip_prefix(&prefix_slash) {
            rest.to_string()
        } else {
            full_key.to_string()
        }
    }

    async fn send_signed(
        &self,
        method: Method,
        object_key: Option<&str>,
        query: &[(&str, &str)],
        extra_headers: HeaderMap,
        body: Vec<u8>,
    ) -> Result<(StatusCode, HeaderMap, Vec<u8>), TargetS3Error> {
        let creds = self.require_credentials()?;
        let parsed_origin = Url::parse(&self.config.endpoint_origin)
            .map_err(|_| TargetS3Error::internal("invalid S3 endpoint origin"))?;
        let host_header = match parsed_origin.port() {
            Some(p) => format!("{}:{p}", parsed_origin.host_str().unwrap_or_default()),
            None => parsed_origin.host_str().unwrap_or_default().to_string(),
        };

        let mut path_segments: Vec<String> = Vec::new();
        if !self.config.endpoint_base_path.is_empty() {
            for seg in self.config.endpoint_base_path.split('/') {
                if !seg.is_empty() {
                    path_segments.push(encode_s3_segment(seg));
                }
            }
        }
        path_segments.push(encode_s3_segment(&self.config.bucket));
        if let Some(full) = object_key {
            if !full.is_empty() {
                for seg in full.split('/') {
                    path_segments.push(encode_s3_segment(seg));
                }
            }
        }
        let canonical_uri = if path_segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", path_segments.join("/"))
        };

        let mut encoded_query: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (encode_uri_component(k), encode_uri_component(v)))
            .collect();
        encoded_query.sort();
        let canonical_query = encoded_query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");

        let full_url = if canonical_query.is_empty() {
            format!("{}{}", self.config.endpoint_origin, canonical_uri)
        } else {
            format!(
                "{}{}?{}",
                self.config.endpoint_origin, canonical_uri, canonical_query
            )
        };

        let payload_hash = sha256_hex(&body);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let (date_stamp, amz_date) = format_amz_datetime(now_secs);

        let mut headers = extra_headers;
        if let Ok(hv) = HeaderValue::from_str(&host_header) {
            headers.insert(HeaderName::from_static("host"), hv);
        }
        headers.insert(
            HeaderName::from_static("x-amz-date"),
            HeaderValue::from_str(&amz_date)
                .map_err(|_| TargetS3Error::internal("bad date header"))?,
        );
        headers.insert(
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderValue::from_str(&payload_hash)
                .map_err(|_| TargetS3Error::internal("bad hash header"))?,
        );
        if let Some(ref owner) = self.config.expected_bucket_owner {
            if let Ok(hv) = HeaderValue::from_str(owner) {
                headers.insert(HeaderName::from_static("x-amz-expected-bucket-owner"), hv);
            }
        }
        if let Some(ref token) = creds.session_token {
            headers.insert(
                HeaderName::from_static("x-amz-security-token"),
                HeaderValue::from_str(token)
                    .map_err(|_| TargetS3Error::internal("bad session token header"))?,
            );
        }

        let mut canonical_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, val) in &headers {
            let key = name.as_str().to_ascii_lowercase();
            let v = collapse_ws(val.to_str().unwrap_or(""));
            canonical_map.entry(key).or_default().push(v);
        }

        let mut canonical_headers_str = String::new();
        let mut signed_names: Vec<String> = Vec::with_capacity(canonical_map.len());
        for (name, values) in &canonical_map {
            canonical_headers_str.push_str(name);
            canonical_headers_str.push(':');
            canonical_headers_str.push_str(&values.join(","));
            canonical_headers_str.push('\n');
            signed_names.push(name.clone());
        }
        let signed_headers = signed_names.join(";");

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method.as_str(),
            canonical_uri,
            canonical_query,
            canonical_headers_str,
            signed_headers,
            payload_hash
        );
        let scope = format!("{}/{}/s3/aws4_request", date_stamp, self.config.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            amz_date,
            scope,
            sha256_hex(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", creds.secret_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.config.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            creds.access_key, scope, signed_headers, signature
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            HeaderValue::from_str(&authorization)
                .map_err(|_| TargetS3Error::internal("bad authorization header"))?,
        );

        let mut req_builder = self.client.request(method.clone(), &full_url);
        for (name, val) in &headers {
            if name.as_str().eq_ignore_ascii_case("host") {
                continue;
            }
            req_builder = req_builder.header(name, val);
        }
        let _ = EMPTY_SHA256_HEX;

        let resp = req_builder.body(body).send().await.map_err(|exc| {
            TargetS3Error::unavailable(format!("blocked-target-unavailable: {exc}"))
        })?;

        let status = resp.status();
        let resp_headers = resp.headers().clone();
        if status.is_success() || method == Method::HEAD {
            let bytes = if method == Method::HEAD {
                Vec::new()
            } else {
                resp.bytes()
                    .await
                    .map_err(|exc| {
                        TargetS3Error::unavailable(format!("blocked-target-unavailable: {exc}"))
                    })?
                    .to_vec()
            };
            return Ok((status, resp_headers, bytes));
        }

        let err_bytes = resp.bytes().await.unwrap_or_default();
        let bounded = &err_bytes[..err_bytes.len().min(MAX_ERROR_BODY_BYTES)];
        Ok((status, resp_headers, bounded.to_vec()))
    }

    pub async fn stat(&self, key: &str) -> Result<Option<TargetObjectMeta>, TargetS3Error> {
        let full = self.full_key(key)?;
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("x-amz-checksum-mode"),
            HeaderValue::from_static("ENABLED"),
        );
        let (mut status, mut resp_headers, mut err_body) = self
            .send_signed(Method::HEAD, Some(&full), &[], h, Vec::new())
            .await?;

        if !status.is_success() && status != StatusCode::NOT_FOUND {
            let err_code = extract_s3_error_code(&err_body);
            let unsupported = (status == StatusCode::BAD_REQUEST
                || status == StatusCode::NOT_IMPLEMENTED)
                && matches!(
                    err_code.as_str(),
                    "InvalidArgument"
                        | "InvalidRequest"
                        | "NotImplemented"
                        | "XNotImplemented"
                        | ""
                );
            if unsupported {
                let (s2, rh2, eb2) = self
                    .send_signed(Method::HEAD, Some(&full), &[], HeaderMap::new(), Vec::new())
                    .await?;
                status = s2;
                resp_headers = rh2;
                err_body = eb2;
            }
        }

        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(map_s3_status_error(status, &err_body, "stat"));
        }

        let size = header_str(&resp_headers, "content-length")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let etag = normalize_etag(header_str(&resp_headers, "etag"));
        let sha256 = header_str(&resp_headers, "x-amz-meta-sha256")
            .or_else(|| header_str(&resp_headers, "x-amz-meta-checksum-sha256"))
            .map(ToOwned::to_owned);
        let version_id = header_str(&resp_headers, "x-amz-version-id").map(ToOwned::to_owned);
        let last_modified =
            header_str(&resp_headers, "last-modified").and_then(parse_http_date_to_utc_iso);
        let (provider_sha256, provider_checksum_type) = extract_provider_checksum(&resp_headers);

        Ok(Some(TargetObjectMeta {
            key: key.to_string(),
            size,
            etag,
            sha256,
            last_modified,
            version_id,
            provider_sha256,
            provider_checksum_type,
        }))
    }

    pub async fn get_bytes(
        &self,
        key: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Option<Vec<u8>>, TargetS3Error> {
        let full = self.full_key(key)?;
        let mut h = HeaderMap::new();
        if offset > 0 || length.is_some() {
            let range = match length {
                None => format!("bytes={offset}-"),
                Some(0) => format!("bytes={offset}-{offset}"),
                Some(len) => format!("bytes={offset}-{}", offset.saturating_add(len - 1)),
            };
            h.insert(
                reqwest::header::RANGE,
                HeaderValue::from_str(&range)
                    .map_err(|_| TargetS3Error::invalid_payload("invalid range header"))?,
            );
        }
        let (status, _rh, body) = self
            .send_signed(Method::GET, Some(&full), &[], h, Vec::new())
            .await?;
        if status == StatusCode::NOT_FOUND || matches_not_found_xml(&body) {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "get"));
        }
        Ok(Some(body))
    }

    pub async fn put_if_absent(
        &self,
        key: &str,
        data: &[u8],
        checksum_sha256: Option<&str>,
        content_type: &str,
    ) -> Result<TargetPutResult, TargetS3Error> {
        let digest = sha256_hex(data);
        if let Some(expected) = checksum_sha256 {
            if digest != expected {
                return Err(TargetS3Error::internal(
                    "object checksum mismatch before put",
                ));
            }
        }
        let full = self.full_key(key)?;
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("if-none-match"),
            HeaderValue::from_static("*"),
        );
        h.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        h.insert(
            HeaderName::from_static("x-amz-meta-sha256"),
            HeaderValue::from_str(&digest)
                .map_err(|_| TargetS3Error::internal("bad sha header"))?,
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-algorithm"),
            HeaderValue::from_static("SHA256"),
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-sha256"),
            HeaderValue::from_str(&b64_sha256(data))
                .map_err(|_| TargetS3Error::internal("bad b64 sha header"))?,
        );

        let (status, resp_headers, body) = self
            .send_signed(Method::PUT, Some(&full), &[], h, data.to_vec())
            .await?;
        if status.is_success() {
            return Ok(TargetPutResult {
                key: key.to_string(),
                etag: normalize_etag(header_str(&resp_headers, "etag")),
                size: data.len() as u64,
                created: true,
                version_id: header_str(&resp_headers, "x-amz-version-id").map(ToOwned::to_owned),
                server_date: header_str(&resp_headers, "date").map(ToOwned::to_owned),
            });
        }

        if matches_precondition_or_conflict(status, &body) {
            if let Some(existing) = self.stat(key).await? {
                if existing.sha256.as_deref() == Some(digest.as_str()) {
                    return Ok(TargetPutResult {
                        key: key.to_string(),
                        etag: existing.etag,
                        size: existing.size,
                        created: false,
                        version_id: existing.version_id,
                        server_date: header_str(&resp_headers, "date").map(ToOwned::to_owned),
                    });
                }
                if existing.size == data.len() as u64 {
                    if let Some(remote_bytes) = self.get_bytes(key, 0, None).await? {
                        if remote_bytes == data {
                            return Ok(TargetPutResult {
                                key: key.to_string(),
                                etag: existing.etag,
                                size: existing.size,
                                created: false,
                                version_id: existing.version_id,
                                server_date: header_str(&resp_headers, "date")
                                    .map(ToOwned::to_owned),
                            });
                        }
                    }
                }
            }
        }
        Err(map_s3_status_error(status, &body, "create"))
    }

    pub async fn put_if_match(
        &self,
        key: &str,
        data: &[u8],
        expected_etag: &str,
        checksum_sha256: Option<&str>,
        content_type: &str,
    ) -> Result<TargetPutResult, TargetS3Error> {
        let digest = sha256_hex(data);
        if let Some(expected) = checksum_sha256 {
            if digest != expected {
                return Err(TargetS3Error::internal(
                    "object checksum mismatch before put",
                ));
            }
        }
        let full = self.full_key(key)?;
        let norm_etag = normalize_etag(Some(expected_etag));
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::IF_MATCH,
            HeaderValue::from_str(&norm_etag)
                .map_err(|_| TargetS3Error::invalid_payload("invalid expected etag"))?,
        );
        h.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        h.insert(
            HeaderName::from_static("x-amz-meta-sha256"),
            HeaderValue::from_str(&digest)
                .map_err(|_| TargetS3Error::internal("bad sha header"))?,
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-algorithm"),
            HeaderValue::from_static("SHA256"),
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-sha256"),
            HeaderValue::from_str(&b64_sha256(data))
                .map_err(|_| TargetS3Error::internal("bad b64 sha header"))?,
        );

        let (status, resp_headers, body) = self
            .send_signed(Method::PUT, Some(&full), &[], h, data.to_vec())
            .await?;
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "replace"));
        }
        Ok(TargetPutResult {
            key: key.to_string(),
            etag: normalize_etag(header_str(&resp_headers, "etag")),
            size: data.len() as u64,
            created: false,
            version_id: header_str(&resp_headers, "x-amz-version-id").map(ToOwned::to_owned),
            server_date: header_str(&resp_headers, "date").map(ToOwned::to_owned),
        })
    }

    pub async fn delete_if_match(
        &self,
        key: &str,
        expected_etag: Option<&str>,
    ) -> Result<bool, TargetS3Error> {
        if let Some(etag) = expected_etag {
            let Some(current) = self.stat(key).await? else {
                return Ok(false);
            };
            if current.etag != normalize_etag(Some(etag)) {
                return Err(TargetS3Error::precondition(
                    "conditional-delete-failed: etag mismatch",
                ));
            }
        }
        let full = self.full_key(key)?;
        let (status, _rh, body) = self
            .send_signed(
                Method::DELETE,
                Some(&full),
                &[],
                HeaderMap::new(),
                Vec::new(),
            )
            .await?;
        if status == StatusCode::NOT_FOUND || matches_not_found_xml(&body) {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "delete"));
        }
        Ok(true)
    }

    pub async fn list_objects(
        &self,
        prefix: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<TargetListPage, TargetS3Error> {
        let full_prefix = self.full_key(prefix)?;
        let max_keys = limit.clamp(1, 1000).to_string();
        let mut query: Vec<(&str, &str)> = vec![
            ("list-type", "2"),
            ("max-keys", &max_keys),
            ("prefix", &full_prefix),
        ];
        if let Some(tok) = cursor {
            if !tok.is_empty() {
                query.push(("continuation-token", tok));
            }
        }
        let (status, _rh, body) = self
            .send_signed(Method::GET, None, &query, HeaderMap::new(), Vec::new())
            .await?;
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "list"));
        }
        let xml = String::from_utf8_lossy(&body);
        Ok(parse_list_objects_v2(&xml, |full| self.strip_prefix(full)))
    }

    pub async fn begin_multipart(
        &self,
        key: &str,
        checksum_sha256: &str,
    ) -> Result<TargetMultipartUpload, TargetS3Error> {
        let full = self.full_key(key)?;
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("x-amz-meta-sha256"),
            HeaderValue::from_str(checksum_sha256)
                .map_err(|_| TargetS3Error::internal("bad sha header"))?,
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-algorithm"),
            HeaderValue::from_static("SHA256"),
        );
        let (status, _rh, body) = self
            .send_signed(Method::POST, Some(&full), &[("uploads", "")], h, Vec::new())
            .await?;
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "begin-multipart"));
        }
        let xml = String::from_utf8_lossy(&body);
        let upload_id = extract_xml_tag(&xml, "UploadId").ok_or_else(|| {
            TargetS3Error::unavailable("S3 CreateMultipartUpload missing UploadId")
        })?;
        Ok(TargetMultipartUpload {
            key: key.to_string(),
            upload_id,
            checksum_sha256: checksum_sha256.to_string(),
            parts: Vec::new(),
            expected_size: None,
        })
    }

    pub async fn upload_part(
        &self,
        upload: &mut TargetMultipartUpload,
        part_number: u32,
        data: &[u8],
        checksum_sha256: Option<&str>,
    ) -> Result<MultipartPart, TargetS3Error> {
        let digest = sha256_hex(data);
        if let Some(expected) = checksum_sha256 {
            if digest != expected {
                return Err(TargetS3Error::internal("multipart part checksum mismatch"));
            }
        }
        let full = self.full_key(&upload.key)?;
        let part_num_str = part_number.to_string();
        let b64 = b64_sha256(data);
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("x-amz-checksum-algorithm"),
            HeaderValue::from_static("SHA256"),
        );
        h.insert(
            HeaderName::from_static("x-amz-checksum-sha256"),
            HeaderValue::from_str(&b64).map_err(|_| TargetS3Error::internal("bad b64 header"))?,
        );
        let (status, resp_headers, body) = self
            .send_signed(
                Method::PUT,
                Some(&full),
                &[
                    ("partNumber", &part_num_str),
                    ("uploadId", &upload.upload_id),
                ],
                h,
                data.to_vec(),
            )
            .await?;
        if !status.is_success() {
            return Err(map_s3_status_error(status, &body, "upload-part"));
        }
        let part = MultipartPart {
            part_number,
            etag: normalize_etag(header_str(&resp_headers, "etag")),
            size: data.len() as u64,
            checksum_sha256: Some(b64),
        };
        upload.parts.retain(|p| p.part_number != part_number);
        upload.parts.push(part.clone());
        upload.parts.sort_by_key(|p| p.part_number);
        Ok(part)
    }

    pub async fn list_multipart_parts(
        &self,
        upload: &TargetMultipartUpload,
    ) -> Result<Vec<MultipartPart>, TargetS3Error> {
        let full = self.full_key(&upload.key)?;
        let mut marker: Option<String> = None;
        let mut out = Vec::new();
        loop {
            let mut query: Vec<(&str, &str)> = vec![("uploadId", &upload.upload_id)];
            let marker_val = marker.clone().unwrap_or_default();
            if !marker_val.is_empty() {
                query.push(("part-number-marker", &marker_val));
            }
            let (status, _rh, body) = self
                .send_signed(
                    Method::GET,
                    Some(&full),
                    &query,
                    HeaderMap::new(),
                    Vec::new(),
                )
                .await?;
            if !status.is_success() {
                return Err(map_s3_status_error(status, &body, "list-parts"));
            }
            let xml = String::from_utf8_lossy(&body);
            let (mut page_parts, truncated, next_marker) = parse_list_parts(&xml);
            out.append(&mut page_parts);
            if !truncated {
                break;
            }
            marker = next_marker;
            if marker.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn complete_multipart_if_absent(
        &self,
        upload: &TargetMultipartUpload,
    ) -> Result<TargetPutResult, TargetS3Error> {
        let full = self.full_key(&upload.key)?;
        let mut parts = upload.parts.clone();
        parts.sort_by_key(|p| p.part_number);
        let mut xml_body = String::from("<CompleteMultipartUpload>");
        for p in &parts {
            xml_body.push_str("<Part>");
            xml_body.push_str(&format!("<PartNumber>{}</PartNumber>", p.part_number));
            xml_body.push_str(&format!("<ETag>{}</ETag>", escape_xml(&p.etag)));
            if let Some(ref csum) = p.checksum_sha256 {
                xml_body.push_str(&format!(
                    "<ChecksumSHA256>{}</ChecksumSHA256>",
                    escape_xml(csum)
                ));
            }
            xml_body.push_str("</Part>");
        }
        xml_body.push_str("</CompleteMultipartUpload>");

        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("if-none-match"),
            HeaderValue::from_static("*"),
        );
        h.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml"),
        );
        let (status, resp_headers, body) = self
            .send_signed(
                Method::POST,
                Some(&full),
                &[("uploadId", &upload.upload_id)],
                h,
                xml_body.into_bytes(),
            )
            .await?;

        let total_size: u64 = parts.iter().map(|p| p.size).sum();
        if status.is_success() {
            let xml = String::from_utf8_lossy(&body);
            let etag = extract_xml_tag(&xml, "ETag")
                .map(|e| normalize_etag(Some(&e)))
                .unwrap_or_else(|| normalize_etag(header_str(&resp_headers, "etag")));
            return Ok(TargetPutResult {
                key: upload.key.clone(),
                etag,
                size: total_size,
                created: true,
                version_id: header_str(&resp_headers, "x-amz-version-id").map(ToOwned::to_owned),
                server_date: header_str(&resp_headers, "date").map(ToOwned::to_owned),
            });
        }

        if let Some(existing) = self.stat(&upload.key).await? {
            let expected_size = upload.expected_size.unwrap_or(total_size);
            if existing.sha256.as_deref() == Some(upload.checksum_sha256.as_str())
                && existing.size == expected_size
            {
                return Ok(TargetPutResult {
                    key: upload.key.clone(),
                    etag: existing.etag,
                    size: existing.size,
                    created: false,
                    version_id: existing.version_id,
                    server_date: header_str(&resp_headers, "date").map(ToOwned::to_owned),
                });
            }
            return Err(TargetS3Error::conflict("object-integrity-unproven"));
        }
        Err(map_s3_status_error(status, &body, "complete-multipart"))
    }

    pub async fn abort_multipart(&self, upload: &TargetMultipartUpload) {
        let Ok(full) = self.full_key(&upload.key) else {
            return;
        };
        let _ = self
            .send_signed(
                Method::DELETE,
                Some(&full),
                &[("uploadId", &upload.upload_id)],
                HeaderMap::new(),
                Vec::new(),
            )
            .await;
    }

    pub async fn server_time(&self) -> Option<String> {
        let query = [("list-type", "2"), ("max-keys", "1")];
        let (status, resp_headers, _) = self
            .send_signed(Method::GET, None, &query, HeaderMap::new(), Vec::new())
            .await
            .ok()?;
        if !status.is_success() {
            return None;
        }
        header_str(&resp_headers, "date").and_then(parse_http_date_to_utc_iso)
    }

    pub async fn detect_versioning(&self) -> Option<bool> {
        let (status, _rh, body) = self
            .send_signed(
                Method::GET,
                None,
                &[("versioning", "")],
                HeaderMap::new(),
                Vec::new(),
            )
            .await
            .ok()?;
        if !status.is_success() {
            return None;
        }
        let xml = String::from_utf8_lossy(&body);
        let ver = match extract_xml_tag(&xml, "Status").as_deref() {
            Some("Enabled") => Some(true),
            Some("Suspended") => Some(false),
            _ => None,
        };
        if let Ok(mut guard) = self.caps.write() {
            guard.versioning = Some(ver.unwrap_or(false));
        }
        ver
    }

    pub async fn check_liveness(&self) -> Value {
        let t0 = Instant::now();
        let observed = now_utc_iso();
        let full = match self.full_key("control/head.json") {
            Ok(f) => f,
            Err(err) => {
                return json!({
                    "status": "unavailable",
                    "observedAt": observed,
                    "latencyMs": t0.elapsed().as_millis() as u64,
                    "error": err.message,
                });
            }
        };
        match self
            .send_signed(Method::HEAD, Some(&full), &[], HeaderMap::new(), Vec::new())
            .await
        {
            Ok((status, _, _)) if status.is_success() || status == StatusCode::NOT_FOUND => {
                json!({
                    "status": "available",
                    "observedAt": observed,
                    "latencyMs": t0.elapsed().as_millis() as u64,
                })
            }
            Ok((status, _, body)) => {
                let err = map_s3_status_error(status, &body, "head");
                json!({
                    "status": "unavailable",
                    "observedAt": observed,
                    "latencyMs": t0.elapsed().as_millis() as u64,
                    "error": err.message,
                })
            }
            Err(err) => json!({
                "status": "unavailable",
                "observedAt": observed,
                "latencyMs": t0.elapsed().as_millis() as u64,
                "error": err.message,
            }),
        }
    }

    pub async fn probe_capabilities(&self) -> Value {
        let mut results: serde_json::Map<String, Value> = serde_json::Map::new();
        let nonce = random_hex_16();
        let key = format!("control/probe/{nonce}.bin");
        let payload = b"deepseek-infra-capability-probe-v1\n";
        let replace_payload = b"deepseek-infra-capability-probe-v1-replaced\n";
        let payload_sha = sha256_hex(payload);
        let replace_sha = sha256_hex(replace_payload);

        let created = match self
            .put_if_absent(
                &key,
                payload,
                Some(&payload_sha),
                "application/octet-stream",
            )
            .await
        {
            Ok(res) => {
                results.insert("conditional-create".into(), Value::String("PASS".into()));
                Some(res)
            }
            Err(_) => {
                results.insert("conditional-create".into(), Value::String("FAIL".into()));
                None
            }
        };

        if let Some(ref c_res) = created {
            match self.stat(&key).await {
                Ok(Some(single))
                    if single.size == payload.len() as u64
                        && single.provider_checksum_type.as_deref() == Some("FULL_OBJECT")
                        && single.provider_sha256.as_deref() == Some(payload_sha.as_str()) =>
                {
                    results.insert(
                        "single-provider-sha256".into(),
                        Value::String("PASS".into()),
                    );
                }
                _ => {
                    results.insert(
                        "single-provider-sha256".into(),
                        Value::String("FAIL".into()),
                    );
                }
            }
            match self
                .put_if_match(
                    &key,
                    replace_payload,
                    &c_res.etag,
                    Some(&replace_sha),
                    "application/octet-stream",
                )
                .await
            {
                Ok(_) => {
                    results.insert("conditional-replace".into(), Value::String("PASS".into()));
                }
                Err(_) => {
                    results.insert("conditional-replace".into(), Value::String("FAIL".into()));
                }
            }
            match self.get_bytes(&key, 0, Some(8)).await {
                Ok(Some(_)) => {
                    results.insert("range-get".into(), Value::String("PASS".into()));
                }
                _ => {
                    results.insert("range-get".into(), Value::String("FAIL".into()));
                }
            }
            match self.list_objects("control/probe/", None, 1000).await {
                Ok(_) => {
                    results.insert("list-pagination".into(), Value::String("PASS".into()));
                }
                _ => {
                    results.insert("list-pagination".into(), Value::String("FAIL".into()));
                }
            }

            let mp_key = format!("control/probe/{nonce}.mp.bin");
            let mut mp_ok = false;
            let mut mp_checksum_ok = false;
            let mut mp_provider_ok = false;
            if let Ok(mut up) = self.begin_multipart(&mp_key, &payload_sha).await {
                up.expected_size = Some(payload.len() as u64);
                if self
                    .upload_part(&mut up, 1, payload, Some(&payload_sha))
                    .await
                    .is_ok()
                    && self.complete_multipart_if_absent(&up).await.is_ok()
                {
                    mp_ok = true;
                    if let Ok(Some(completed)) = self.stat(&mp_key).await {
                        if completed.sha256.as_deref() == Some(payload_sha.as_str())
                            && completed.size == payload.len() as u64
                        {
                            mp_checksum_ok = true;
                        }
                        if completed.size == payload.len() as u64
                            && completed.provider_checksum_type.as_deref() == Some("FULL_OBJECT")
                            && completed.provider_sha256.as_deref() == Some(payload_sha.as_str())
                        {
                            mp_provider_ok = true;
                        }
                    }
                }
                let _ = self.delete_if_match(&mp_key, None).await;
            }
            results.insert(
                "multipart-upload".into(),
                Value::String(if mp_ok { "PASS" } else { "FAIL" }.into()),
            );
            results.insert(
                "multipart-checksum".into(),
                Value::String(if mp_checksum_ok { "PASS" } else { "FAIL" }.into()),
            );
            results.insert(
                "multipart-provider-sha256".into(),
                Value::String(if mp_provider_ok { "PASS" } else { "FAIL" }.into()),
            );
            let del_ok = self.delete_if_match(&key, None).await.unwrap_or(false);
            results.insert(
                "delete".into(),
                Value::String(if del_ok { "PASS" } else { "FAIL" }.into()),
            );
        } else {
            for name in [
                "single-provider-sha256",
                "conditional-replace",
                "range-get",
                "list-pagination",
                "multipart-upload",
                "multipart-checksum",
                "multipart-provider-sha256",
                "delete",
            ] {
                results.insert(name.into(), Value::String("SKIP".into()));
            }
        }

        let server_date_ok = self.server_time().await.is_some();
        results.insert(
            "server-date".into(),
            Value::String(if server_date_ok { "PASS" } else { "FAIL" }.into()),
        );

        let provider_proven = results
            .get("single-provider-sha256")
            .and_then(Value::as_str)
            == Some("PASS")
            && results
                .get("multipart-provider-sha256")
                .and_then(Value::as_str)
                == Some("PASS");
        self.set_integrity_mode(if provider_proven {
            IntegrityMode::StrongProviderChecksum
        } else {
            IntegrityMode::FullReadback
        });
        let ver = self.detect_versioning().await;
        let mut caps = self.capabilities();
        if let Some(v) = ver {
            caps.versioning = Some(v);
        }
        let cond_ok = results.get("conditional-create").and_then(Value::as_str) == Some("PASS")
            && results.get("conditional-replace").and_then(Value::as_str) == Some("PASS");
        let mp_ok = !caps.multipart_upload
            || results.get("multipart-checksum").and_then(Value::as_str) == Some("PASS");
        let ready = cond_ok && mp_ok;
        let status = if ready {
            "READY"
        } else if cond_ok {
            "object-integrity-unproven"
        } else {
            "unsupported-conditional-target"
        };
        let mut caps_val = serde_json::to_value(&caps).unwrap_or_else(|_| json!({}));
        if let Some(obj) = caps_val.as_object_mut() {
            if let Some(v) = ver {
                obj.insert("versioning".into(), Value::Bool(v));
            }
        }
        json!({
            "status": status,
            "scheduledBackupReady": ready,
            "results": Value::Object(results),
            "capabilities": caps_val,
            "probedAt": now_utc_iso(),
        })
    }
}

// --- Secret / Credential / Config Validation --------------------------------

fn assert_no_secrets_value(val: &Value, context: &str) -> Result<(), TargetS3Error> {
    let mut stack: Vec<&Value> = vec![val];
    while let Some(cur) = stack.pop() {
        match cur {
            Value::Object(map) => {
                for (k, v) in map {
                    let lower = k.to_ascii_lowercase();
                    let is_empty = match v {
                        Value::Null => true,
                        Value::String(s) => s.is_empty(),
                        _ => false,
                    };
                    if SECRET_FIELD_NAMES.contains(&lower.as_str()) && !is_empty {
                        return Err(TargetS3Error::invalid_payload(format!(
                            "cloud credentials must not be stored in {context}"
                        )));
                    }
                    stack.push(v);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    stack.push(item);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn assert_no_secrets_object(
    map: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<(), TargetS3Error> {
    for (k, v) in map {
        let lower = k.to_ascii_lowercase();
        let is_empty = match v {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            _ => false,
        };
        if SECRET_FIELD_NAMES.contains(&lower.as_str()) && !is_empty {
            return Err(TargetS3Error::invalid_payload(format!(
                "cloud credentials must not be stored in {context}"
            )));
        }
    }
    Ok(())
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn allow_insecure_endpoint_env() -> bool {
    matches!(
        env::var("DEEPSEEK_ALLOW_INSECURE_S3_ENDPOINT")
            .ok()
            .as_deref(),
        Some("1" | "true" | "TRUE")
    )
}

fn resolve_region(explicit: Option<String>, profile: Option<&str>) -> String {
    if let Some(r) = explicit {
        return r;
    }
    if let Some(r) = non_empty_env("AWS_REGION")
        .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
        .or_else(|| non_empty_env("DEEPSEEK_WORKER_S3_REGION"))
    {
        return r;
    }
    let prof_name = profile
        .map(ToOwned::to_owned)
        .or_else(|| non_empty_env("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    if let Some(cfg_path) = aws_config_file_path() {
        let section = if prof_name == "default" {
            "default".to_string()
        } else {
            format!("profile {prof_name}")
        };
        if let Some(sec) = read_ini_section(&cfg_path, &section) {
            if let Some(r) = sec.get("region").filter(|s| !s.is_empty()) {
                return r.clone();
            }
        }
    }
    "us-east-1".to_string()
}

pub fn resolve_credentials_opt(
    provider_type: &str,
    profile: Option<&str>,
) -> Option<ResolvedCredentials> {
    match provider_type {
        "environment" => resolve_env_credentials(),
        "aws-profile" => {
            let prof = profile
                .map(ToOwned::to_owned)
                .or_else(|| non_empty_env("AWS_PROFILE"))
                .unwrap_or_else(|| "default".to_string());
            resolve_profile_credentials(&prof)
        }
        "aws-default-chain" => {
            if let Some(prof) = profile {
                if let Some(c) = resolve_profile_credentials(prof) {
                    return Some(c);
                }
            }
            if let Some(c) = resolve_env_credentials() {
                return Some(c);
            }
            let prof = non_empty_env("AWS_PROFILE").unwrap_or_else(|| "default".to_string());
            resolve_profile_credentials(&prof)
        }
        _ => resolve_env_credentials(),
    }
}

fn resolve_env_credentials() -> Option<ResolvedCredentials> {
    if let (Some(access), Some(secret)) = (
        non_empty_env("AWS_ACCESS_KEY_ID"),
        non_empty_env("AWS_SECRET_ACCESS_KEY"),
    ) {
        return Some(ResolvedCredentials {
            access_key: access,
            secret_key: secret,
            session_token: non_empty_env("AWS_SESSION_TOKEN"),
        });
    }
    if let (Some(access), Some(secret)) = (
        non_empty_env("DEEPSEEK_WORKER_S3_ACCESS_KEY"),
        non_empty_env("DEEPSEEK_WORKER_S3_SECRET_KEY"),
    ) {
        return Some(ResolvedCredentials {
            access_key: access,
            secret_key: secret,
            session_token: non_empty_env("DEEPSEEK_WORKER_S3_SESSION_TOKEN"),
        });
    }
    None
}

fn aws_credentials_file_path() -> Option<PathBuf> {
    if let Some(p) = non_empty_env("AWS_SHARED_CREDENTIALS_FILE") {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".aws").join("credentials"))
}

fn aws_config_file_path() -> Option<PathBuf> {
    if let Some(p) = non_empty_env("AWS_CONFIG_FILE") {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".aws").join("config"))
}

fn home_dir() -> Option<PathBuf> {
    non_empty_env("HOME")
        .or_else(|| non_empty_env("USERPROFILE"))
        .map(PathBuf::from)
}

fn read_ini_section(path: &PathBuf, section_name: &str) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_section = false;
    let mut map = HashMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim();
            in_section = name == section_name;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    if map.is_empty() { None } else { Some(map) }
}

fn resolve_profile_credentials(profile: &str) -> Option<ResolvedCredentials> {
    let cred_path = aws_credentials_file_path()?;
    let sec = read_ini_section(&cred_path, profile)?;
    let access = sec.get("aws_access_key_id")?.trim().to_string();
    let secret = sec.get("aws_secret_access_key")?.trim().to_string();
    if access.is_empty() || secret.is_empty() {
        return None;
    }
    let token = sec
        .get("aws_session_token")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(ResolvedCredentials {
        access_key: access,
        secret_key: secret,
        session_token: token,
    })
}

// --- SigV4 & HTTP/XML Utilities ---------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

fn b64_sha256(data: &[u8]) -> String {
    base64_encode(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(TBL[((n >> 6) & 63) as usize] as char);
        out.push(TBL[(n & 63) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(TBL[((n >> 18) & 63) as usize] as char);
            out.push(TBL[((n >> 12) & 63) as usize] as char);
            out.push_str("==");
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(TBL[((n >> 18) & 63) as usize] as char);
            out.push(TBL[((n >> 12) & 63) as usize] as char);
            out.push(TBL[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn base64_decode_strict(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push(((a << 2) | (b >> 4)) as u8);
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            out.push(((a << 2) | (b >> 4)) as u8);
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push(((a << 2) | (b >> 4)) as u8);
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
            out.push((((c & 0x3) << 6) | d) as u8);
        }
    }
    Some(out)
}

fn encode_uri_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn encode_s3_segment(s: &str) -> String {
    encode_uri_component(s)
}

fn collapse_ws(s: &str) -> String {
    let trimmed = s.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_ws = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn normalize_etag(raw: Option<&str>) -> String {
    let Some(v) = raw else {
        return String::new();
    };
    let mut text = v.trim();
    if let Some(stripped) = text.strip_prefix("W/") {
        text = stripped.trim();
    }
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        text.to_string()
    } else if text.is_empty() {
        String::new()
    } else {
        format!("\"{text}\"")
    }
}

fn extract_provider_checksum(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let ctype = header_str(headers, "x-amz-checksum-type").map(ToOwned::to_owned);
    let encoded = header_str(headers, "x-amz-checksum-sha256");
    if ctype.as_deref() != Some("FULL_OBJECT") {
        return (None, ctype);
    }
    let Some(enc) = encoded else {
        return (None, ctype);
    };
    let decoded = base64_decode_strict(enc)
        .filter(|b| b.len() == 32)
        .map(|b| hex_lower(&b));
    (decoded, ctype)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = y + if m <= 2 { 1 } else { 0 };
    (yr, m as u32, d as u32)
}

fn format_amz_datetime(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (y, m, d) = civil_from_days(days);
    let date_stamp = format!("{y:04}{m:02}{d:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{min:02}{sec:02}Z");
    (date_stamp, amz_date)
}

fn now_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Parse HTTP IMF-fixdate (e.g. `Sat, 28 Nov 2026 17:15:27 GMT`) into ISO-8601 UTC.
pub fn parse_http_date_to_utc_iso(raw: &str) -> Option<String> {
    let cleaned = raw.trim();
    // Format: "Wdy, DD Mon YYYY HH:MM:SS GMT"
    let after_comma = cleaned
        .split_once(',')
        .map(|(_, rest)| rest.trim())
        .unwrap_or(cleaned);
    let parts: Vec<&str> = after_comma.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: u32 = hms.next()?.parse().ok()?;
    let minute: u32 = hms.next()?.parse().ok()?;
    let second: u32 = hms.next()?.parse().ok()?;
    if day == 0 || day > 31 || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn random_hex_16() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let hash = Sha256::digest(format!("{nanos}:{pid}:probe").as_bytes());
    hex_lower(&hash[..8])
}

// --- XML Parsing & S3 Error Mapping -----------------------------------------

fn unescape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    if let Some(hex_digits) = entity.strip_prefix("#x") {
                        if let Ok(cp) = u32::from_str_radix(hex_digits, 16) {
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        }
                    } else if let Some(dec_digits) = entity.strip_prefix('#') {
                        if let Ok(cp) = dec_digits.parse::<u32>() {
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        }
                    } else {
                        out.push('&');
                        out.push_str(entity);
                        out.push(';');
                    }
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(unescape_xml(&xml[start..start + end]))
}

fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let body_start = start + open.len();
        if let Some(end_rel) = rest[body_start..].find(&close) {
            blocks.push(&rest[body_start..body_start + end_rel]);
            rest = &rest[body_start + end_rel + close.len()..];
        } else {
            break;
        }
    }
    blocks
}

fn extract_s3_error_code(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    extract_xml_tag(&text, "Code").unwrap_or_default()
}

fn matches_not_found_xml(body: &[u8]) -> bool {
    let code = extract_s3_error_code(body);
    matches!(code.as_str(), "NoSuchKey" | "404" | "NotFound")
}

fn matches_precondition_or_conflict(status: StatusCode, body: &[u8]) -> bool {
    let code = extract_s3_error_code(body);
    status == StatusCode::PRECONDITION_FAILED
        || status == StatusCode::CONFLICT
        || matches!(
            code.as_str(),
            "PreconditionFailed" | "ConditionalRequestConflict" | "412" | "409"
        )
}

fn map_s3_status_error(status: StatusCode, body: &[u8], action: &str) -> TargetS3Error {
    let code = extract_s3_error_code(body);
    let code_u16 = status.as_u16();
    if matches!(code.as_str(), "NoSuchUpload" | "NoSuchMultipartUpload")
        || (status == StatusCode::NOT_FOUND && action == "list-parts")
    {
        return TargetS3Error::not_found("multipart-upload-not-found");
    }
    if matches!(code.as_str(), "PreconditionFailed" | "412")
        || status == StatusCode::PRECONDITION_FAILED
    {
        return TargetS3Error::precondition(format!("conditional-{action}-failed: precondition"));
    }
    if matches!(code.as_str(), "ConditionalRequestConflict" | "409")
        || status == StatusCode::CONFLICT
    {
        return TargetS3Error::conflict(format!("conditional-{action}-conflict"));
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        || matches!(
            code.as_str(),
            "AccessDenied" | "InvalidAccessKeyId" | "ExpiredToken" | "TokenRefreshRequired"
        )
    {
        let label = if code.is_empty() {
            code_u16.to_string()
        } else {
            code
        };
        return TargetS3Error::unavailable(format!(
            "blocked-target-unavailable: credential error ({label})"
        ));
    }
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    ) || matches!(
        code.as_str(),
        "SlowDown" | "ServiceUnavailable" | "InternalError" | "RequestTimeout"
    ) {
        let label = if code.is_empty() {
            code_u16.to_string()
        } else {
            code
        };
        return TargetS3Error::unavailable(format!("blocked-target-unavailable: {label}"));
    }
    let detail = if code.is_empty() {
        format!("HTTP {code_u16}")
    } else {
        code
    };
    TargetS3Error::unavailable(format!("s3 {action} failed: {detail}"))
}

fn parse_list_objects_v2(xml: &str, strip: impl Fn(&str) -> String) -> TargetListPage {
    let mut objects = Vec::new();
    for block in extract_xml_blocks(xml, "Contents") {
        let Some(full_key) = extract_xml_tag(block, "Key") else {
            continue;
        };
        let size = extract_xml_tag(block, "Size")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let etag = normalize_etag(extract_xml_tag(block, "ETag").as_deref());
        let last_modified = extract_xml_tag(block, "LastModified");
        objects.push(TargetObjectMeta {
            key: strip(&full_key),
            size,
            etag,
            sha256: None,
            last_modified,
            version_id: None,
            provider_sha256: None,
            provider_checksum_type: None,
        });
    }
    let truncated = extract_xml_tag(xml, "IsTruncated")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let cursor = if truncated {
        extract_xml_tag(xml, "NextContinuationToken").filter(|s| !s.is_empty())
    } else {
        None
    };
    TargetListPage { objects, cursor }
}

fn parse_list_parts(xml: &str) -> (Vec<MultipartPart>, bool, Option<String>) {
    let mut parts = Vec::new();
    for block in extract_xml_blocks(xml, "Part") {
        let Some(num) = extract_xml_tag(block, "PartNumber").and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let etag = normalize_etag(extract_xml_tag(block, "ETag").as_deref());
        let size = extract_xml_tag(block, "Size")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let checksum_sha256 = extract_xml_tag(block, "ChecksumSHA256").filter(|s| !s.is_empty());
        parts.push(MultipartPart {
            part_number: num,
            etag,
            size,
            checksum_sha256,
        });
    }
    let truncated = extract_xml_tag(xml, "IsTruncated")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let next_marker = if truncated {
        extract_xml_tag(xml, "NextPartNumberMarker").filter(|s| !s.is_empty())
    } else {
        None
    };
    (parts, truncated, next_marker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc as StdArc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn target_s3_config_rejects_embedded_secrets_and_invalid_endpoints() {
        for secret_field in [
            "accessKey",
            "accessKeyId",
            "secretAccessKey",
            "sessionToken",
        ] {
            let rec = json!({
                "targetId": "t-1",
                "kind": "s3",
                "bucket": "bkt",
                secret_field: "leaked",
            });
            let err = TargetS3Config::from_record(&rec).unwrap_err();
            assert_eq!(err.kind, TargetS3ErrorKind::InvalidPayload);
        }
        let userinfo = json!({
            "targetId": "t-1",
            "kind": "s3",
            "bucket": "bkt",
            "endpointUrl": "https://user:pass@s3.example.com",
        });
        assert_eq!(
            TargetS3Config::from_record(&userinfo).unwrap_err().kind,
            TargetS3ErrorKind::InvalidPayload
        );
        let bad_provider = json!({
            "targetId": "t-1",
            "kind": "s3",
            "bucket": "bkt",
            "credentialProvider": {"type": "magic-vault"},
        });
        assert_eq!(
            TargetS3Config::from_record(&bad_provider).unwrap_err().kind,
            TargetS3ErrorKind::InvalidPayload
        );
    }

    #[test]
    fn xml_list_and_date_helpers_round_trip() {
        let xml = r#"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>tok2</NextContinuationToken><Contents><Key>pref/events/ab/cd.json</Key><Size>42</Size><ETag>"deadbeef"</ETag><LastModified>2026-11-28T10:00:00.000Z</LastModified></Contents></ListBucketResult>"#;
        let page = parse_list_objects_v2(xml, |k| k.strip_prefix("pref/").unwrap_or(k).to_string());
        assert_eq!(page.cursor.as_deref(), Some("tok2"));
        assert_eq!(page.objects.len(), 1);
        assert_eq!(page.objects[0].key, "events/ab/cd.json");
        assert_eq!(page.objects[0].size, 42);
        assert_eq!(page.objects[0].etag, "\"deadbeef\"");
        assert_eq!(
            parse_http_date_to_utc_iso("Sat, 28 Nov 2026 17:15:27 GMT").as_deref(),
            Some("2026-11-28T17:15:27Z")
        );
    }

    type MockS3Entry = (Vec<u8>, Option<String>, Option<String>);

    #[derive(Default)]
    struct MockS3State {
        objects: HashMap<String, MockS3Entry>,
        saw_sigv4: bool,
    }

    async fn spawn_mock_s3() -> (String, StdArc<Mutex<MockS3State>>) {
        let state = StdArc::new(Mutex::new(MockS3State::default()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st_conn = st.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head_str.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut req_parts = req_line.split_whitespace();
                    let method = req_parts.next().unwrap_or("");
                    let target = req_parts.next().unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let mut hdrs: HashMap<String, String> = HashMap::new();
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':') {
                            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let content_len: usize = hdrs
                        .get("content-length")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    while buf.len() < header_end + 4 + content_len {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = buf[header_end + 4..].to_vec();
                    let has_auth = hdrs
                        .get("authorization")
                        .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 "));
                    let (status_line, extra_hdrs, resp_body) = {
                        let mut guard = st_conn.lock().unwrap();
                        if has_auth {
                            guard.saw_sigv4 = true;
                        }
                        let key = path.trim_start_matches("/bkt/");
                        match (method, path) {
                            ("GET", "/bkt") if query.contains("versioning") => (
                                "200 OK",
                                vec![("Date", "Sat, 28 Nov 2026 17:15:27 GMT".to_string())],
                                b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
                            ),
                            ("GET", "/bkt") if query.contains("list-type=2") => {
                                let pfx = query
                                    .split('&')
                                    .find_map(|p| p.strip_prefix("prefix="))
                                    .unwrap_or("")
                                    .replace("%2F", "/")
                                    .replace("%2f", "/");
                                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                                let mut keys: Vec<_> = guard.objects.keys().cloned().collect();
                                keys.sort();
                                for k in keys {
                                    if k.starts_with(&pfx) {
                                        let (b, _, _) = &guard.objects[&k];
                                        let etag = format!("\"{}\"", sha256_hex(b));
                                        xml.push_str(&format!(
                                            "<Contents><Key>{k}</Key><Size>{}</Size><ETag>{etag}</ETag></Contents>",
                                            b.len()
                                        ));
                                    }
                                }
                                xml.push_str("</ListBucketResult>");
                                (
                                    "200 OK",
                                    vec![("Date", "Sat, 28 Nov 2026 17:15:27 GMT".to_string())],
                                    xml.into_bytes(),
                                )
                            }
                            ("PUT", _) => {
                                let if_none = hdrs.get("if-none-match").map(String::as_str);
                                let if_match = hdrs.get("if-match").map(String::as_str);
                                if if_none == Some("*") && guard.objects.contains_key(key) {
                                    ("412 Precondition Failed", vec![], Vec::new())
                                } else if let Some(exp) = if_match {
                                    let cur = guard.objects.get(key).map(|v| format!("\"{}\"", sha256_hex(&v.0)));
                                    if cur.as_deref() != Some(exp) {
                                        ("412 Precondition Failed", vec![], Vec::new())
                                    } else {
                                        let sha = hdrs.get("x-amz-meta-sha256").cloned();
                                        let csum = hdrs.get("x-amz-checksum-sha256").cloned();
                                        let etag = format!("\"{}\"", sha256_hex(&body));
                                        guard.objects.insert(key.to_string(), (body, sha, csum));
                                        ("200 OK", vec![("ETag", etag)], Vec::new())
                                    }
                                } else {
                                    let sha = hdrs.get("x-amz-meta-sha256").cloned();
                                    let csum = hdrs.get("x-amz-checksum-sha256").cloned();
                                    let etag = format!("\"{}\"", sha256_hex(&body));
                                    guard.objects.insert(key.to_string(), (body, sha, csum));
                                    ("200 OK", vec![("ETag", etag)], Vec::new())
                                }
                            }
                            ("HEAD", _) => {
                                if let Some((b, sha, csum)) = guard.objects.get(key) {
                                    let mut rh = vec![
                                        ("ETag", format!("\"{}\"", sha256_hex(b))),
                                        ("Content-Length", b.len().to_string()),
                                        ("x-amz-checksum-type", "FULL_OBJECT".to_string()),
                                    ];
                                    if let Some(s) = sha {
                                        rh.push(("x-amz-meta-sha256", s.clone()));
                                    }
                                    if let Some(c) = csum {
                                        rh.push(("x-amz-checksum-sha256", c.clone()));
                                    }
                                    ("200 OK", rh, Vec::new())
                                } else {
                                    ("404 Not Found", vec![], Vec::new())
                                }
                            }
                            ("GET", _) => {
                                if let Some((b, _, _)) = guard.objects.get(key) {
                                    ("200 OK", vec![], b.clone())
                                } else {
                                    ("404 Not Found", vec![], Vec::new())
                                }
                            }
                            ("DELETE", _) => {
                                guard.objects.remove(key);
                                ("204 No Content", vec![], Vec::new())
                            }
                            _ => ("404 Not Found", vec![], Vec::new()),
                        }
                    };
                    let has_content_length = extra_hdrs
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
                    let mut resp_head = format!("HTTP/1.1 {status_line}\r\n");
                    if !has_content_length {
                        resp_head.push_str(&format!("Content-Length: {}\r\n", resp_body.len()));
                    }
                    resp_head.push_str("Connection: close\r\n");
                    for (k, v) in extra_hdrs {
                        resp_head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp_head.push_str("\r\n");
                    let _ = stream.write_all(resp_head.as_bytes()).await;
                    if !resp_body.is_empty() {
                        let _ = stream.write_all(&resp_body).await;
                    }
                });
            }
        });
        (format!("http://{addr}"), state)
    }

    #[tokio::test]
    async fn s3_target_store_conditional_put_stat_list_and_delete() {
        let (endpoint, state) = spawn_mock_s3().await;
        let rec = json!({
            "targetId": "t-s3",
            "kind": "s3",
            "bucket": "bkt",
            "prefix": "pref",
            "endpointUrl": endpoint,
            "region": "us-east-1",
        });
        let creds = ResolvedCredentials {
            access_key: "ak".into(),
            secret_key: "sk".into(),
            session_token: None,
        };
        let store = TargetS3Store::open_from_record_with_credentials(&rec, Some(creds)).unwrap();
        let data = b"hello-s3".to_vec();
        let digest = sha256_hex(&data);
        let p1 = store
            .put_if_absent("k1.txt", &data, Some(&digest), "text/plain")
            .await
            .unwrap();
        assert!(p1.created);
        // Same content converges idempotently.
        let p2 = store
            .put_if_absent("k1.txt", &data, Some(&digest), "text/plain")
            .await
            .unwrap();
        assert!(!p2.created);
        // Different content with create-only returns PreconditionFailed.
        let conflict = store
            .put_if_absent("k1.txt", b"other", None, "text/plain")
            .await
            .unwrap_err();
        assert_eq!(conflict.kind, TargetS3ErrorKind::PreconditionFailed);

        let st = store.stat("k1.txt").await.unwrap().unwrap();
        assert_eq!(st.size, 8);
        assert_eq!(st.provider_sha256.as_deref(), Some(digest.as_str()));

        let listed = store.list_objects("", None, 100).await.unwrap();
        assert_eq!(listed.objects.len(), 1);
        assert_eq!(listed.objects[0].key, "k1.txt");

        assert!(
            store
                .delete_if_match("k1.txt", Some(&p1.etag))
                .await
                .unwrap()
        );
        assert!(store.stat("k1.txt").await.unwrap().is_none());
        assert!(state.lock().unwrap().saw_sigv4);
    }
}

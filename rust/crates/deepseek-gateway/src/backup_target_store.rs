//! Backend-neutral backup target store and writer lease abstraction for the gateway.
//!
//! Unifies local filesystem targets (including `managed-local` and registered
//! `filesystem` targets) with S3-compatible targets via `deepseek_storage::target_s3`,
//! matching Python `backup_target_store`, `backup_target_s3`, `backup_targets`,
//! `backup_catalog`, and `backup_writer_lease`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use deepseek_policy::app_error::{AppError, codes};
use deepseek_policy::backup_mirror::{dumps_indent_two, fsync_dir, now_iso, parse_iso};
use deepseek_policy::backup_retention::chrono::{DateTime, Duration as ChronoDuration, Utc};
use deepseek_policy::backup_unlock::{inspect_age_bytes_header, inspect_age_file_header};
use deepseek_policy::backup_writer_lease::TargetWriterLease;
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::python_json::{dumps_compact, value_str};
use deepseek_storage::target_s3::{
    TargetListPage, TargetObjectMeta, TargetPutResult, TargetS3Error, TargetS3ErrorKind,
    TargetS3Store, parse_http_date_to_utc_iso,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::backup_catalog_routes::{
    catalog_state, committed_object_inventory, entry_hash, is_object_set, read_entries,
    registered_target, state_sorted,
};
use crate::backup_catalog_write_routes::{
    acquire_target_writer, append_catalog_entry, instance_id_from_environment,
    read_scheduler_fencing_floor, verify_registered_target_ready_readonly,
};
use crate::backup_commit::{
    CommitMarker, GENESIS_COMMIT_HASH, latest_commit, previous_commit_hash, read_commit_markers,
    target_generation,
};
use crate::route_support;

const CATALOG_V2_SCHEMA_VERSION: i64 = 2;
const SNAPSHOT_EVENT_INTERVAL: usize = 128;
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const S3_SINGLE_PUT_MAX_BYTES: usize = 8 * 1024 * 1024;
const S3_MULTIPART_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const S3_WRITER_LEASE_SECONDS: i64 = 300;
const CLOCK_SKEW_SAFETY_SECONDS: i64 = 30;

static S3_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub fn block_on_s3<F, T>(fut: F) -> T
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let rt = S3_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("deepseek-gateway-s3")
            .enable_all()
            .build()
            .expect("gateway S3 runtime init")
    });
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    rt.spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    rx.recv().expect("gateway S3 runtime task terminated")
}

pub fn map_s3_error(err: TargetS3Error) -> AppError {
    let status = match err.kind {
        TargetS3ErrorKind::InvalidPayload => 400,
        TargetS3ErrorKind::NotFound => 404,
        TargetS3ErrorKind::PreconditionFailed => 412,
        TargetS3ErrorKind::Conflict => 409,
        TargetS3ErrorKind::Internal => 500,
        TargetS3ErrorKind::Unavailable => 503,
    };
    let code = match err.kind {
        TargetS3ErrorKind::InvalidPayload => codes::INVALID_PAYLOAD,
        TargetS3ErrorKind::NotFound => codes::NOT_FOUND,
        TargetS3ErrorKind::Internal => codes::INTERNAL,
        _ => codes::INVALID_REQUEST,
    };
    AppError {
        message: err.message,
        code,
        status,
    }
}

#[derive(Clone)]
pub enum TargetStore {
    Filesystem {
        target_id: String,
        root: PathBuf,
    },
    S3 {
        target_id: String,
        store: Arc<TargetS3Store>,
    },
}

impl std::fmt::Debug for TargetStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Filesystem { target_id, root } => f
                .debug_struct("TargetStore::Filesystem")
                .field("target_id", target_id)
                .field("root", root)
                .finish(),
            Self::S3 { target_id, .. } => f
                .debug_struct("TargetStore::S3")
                .field("target_id", target_id)
                .finish(),
        }
    }
}

impl TargetStore {
    pub fn target_id(&self) -> &str {
        match self {
            Self::Filesystem { target_id, .. } | Self::S3 { target_id, .. } => target_id,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Filesystem { .. } => "filesystem",
            Self::S3 { .. } => "s3",
        }
    }

    pub fn filesystem_root(&self) -> Option<&Path> {
        match self {
            Self::Filesystem { root, .. } => Some(root.as_path()),
            Self::S3 { .. } => None,
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::Filesystem { root, .. } => root.to_string_lossy().into_owned(),
            Self::S3 { target_id, .. } => target_id.clone(),
        }
    }

    fn fs_path(root: &Path, rel_key: &str) -> Result<PathBuf, AppError> {
        let norm = rel_key.trim_start_matches('/').replace('\\', "/");
        if norm.is_empty()
            || norm
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(AppError::invalid_payload("invalid object key"));
        }
        let mut path = root.to_path_buf();
        for seg in norm.split('/') {
            path.push(seg);
        }
        Ok(path)
    }

    pub fn stat(&self, rel_key: &str) -> Result<Option<TargetObjectMeta>, AppError> {
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                if !path.is_file() {
                    return Ok(None);
                }
                let Ok(data) = fs::read(&path) else {
                    return Ok(None);
                };
                let digest = sha256_hex(&data);
                Ok(Some(TargetObjectMeta {
                    key: rel_key.trim_start_matches('/').to_string(),
                    size: data.len() as u64,
                    etag: format!("\"{digest}\""),
                    sha256: Some(digest),
                    last_modified: None,
                    version_id: None,
                    provider_sha256: None,
                    provider_checksum_type: None,
                }))
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let k = rel_key.to_string();
                block_on_s3(async move { store.stat(&k).await }).map_err(map_s3_error)
            }
        }
    }

    pub fn exists(&self, rel_key: &str) -> Result<bool, AppError> {
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                Ok(path.is_file())
            }
            Self::S3 { .. } => Ok(self.stat(rel_key)?.is_some()),
        }
    }

    pub fn get_bytes(
        &self,
        rel_key: &str,
        offset: impl Into<Option<u64>>,
        length: Option<u64>,
    ) -> Result<Option<Vec<u8>>, AppError> {
        let offset = offset.into().unwrap_or(0);
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                if !path.is_file() {
                    return Ok(None);
                }
                let mut file =
                    fs::File::open(&path).map_err(|_| route_support::unhandled_error())?;
                if offset > 0 {
                    file.seek(SeekFrom::Start(offset))
                        .map_err(|_| route_support::unhandled_error())?;
                }
                let buf = match length {
                    None => {
                        let mut out = Vec::new();
                        file.read_to_end(&mut out)
                            .map_err(|_| route_support::unhandled_error())?;
                        out
                    }
                    Some(len) => {
                        let mut out = Vec::new();
                        file.take(len)
                            .read_to_end(&mut out)
                            .map_err(|_| route_support::unhandled_error())?;
                        out
                    }
                };
                Ok(Some(buf))
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let k = rel_key.to_string();
                block_on_s3(async move { store.get_bytes(&k, offset, length).await })
                    .map_err(map_s3_error)
            }
        }
    }

    pub fn read_json(&self, rel_key: &str) -> Result<Option<Value>, AppError> {
        let Some(bytes) = self.get_bytes(rel_key, 0, None)? else {
            return Ok(None);
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(None);
        };
        let Ok(val) = serde_json::from_str::<Value>(text) else {
            return Ok(None);
        };
        Ok(val.is_object().then_some(val))
    }

    pub fn put_bytes_if_absent(
        &self,
        rel_key: &str,
        data: &[u8],
        checksum_sha256: Option<&str>,
        content_type: &str,
    ) -> Result<TargetPutResult, AppError> {
        let digest = sha256_hex(data);
        if let Some(expected) = checksum_sha256 {
            if digest != expected {
                return Err(AppError {
                    message: "object checksum mismatch before put".to_string(),
                    code: codes::INTERNAL,
                    status: 500,
                });
            }
        }
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                if path.is_file() {
                    let existing = fs::read(&path).map_err(|_| route_support::unhandled_error())?;
                    if existing == data {
                        return Ok(TargetPutResult {
                            key: rel_key.to_string(),
                            etag: format!("\"{}\"", sha256_hex(&existing)),
                            size: existing.len() as u64,
                            created: false,
                            version_id: None,
                            server_date: Some(now_iso(None)),
                        });
                    }
                    return Err(AppError {
                        message: "conditional-create-failed: object already exists".to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 412,
                    });
                }
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|_| route_support::unhandled_error())?;
                }
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut handle) => {
                        if handle.write_all(data).is_err()
                            || handle.flush().is_err()
                            || handle.sync_all().is_err()
                        {
                            drop(handle);
                            let _ = fs::remove_file(&path);
                            return Err(route_support::unhandled_error());
                        }
                        if let Some(parent) = path.parent() {
                            fsync_dir(parent);
                        }
                        Ok(TargetPutResult {
                            key: rel_key.to_string(),
                            etag: format!("\"{digest}\""),
                            size: data.len() as u64,
                            created: true,
                            version_id: None,
                            server_date: Some(now_iso(None)),
                        })
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let existing =
                            fs::read(&path).map_err(|_| route_support::unhandled_error())?;
                        if existing == data {
                            return Ok(TargetPutResult {
                                key: rel_key.to_string(),
                                etag: format!("\"{}\"", sha256_hex(&existing)),
                                size: existing.len() as u64,
                                created: false,
                                version_id: None,
                                server_date: Some(now_iso(None)),
                            });
                        }
                        Err(AppError {
                            message: "conditional-create-failed: object already exists".to_string(),
                            code: codes::INVALID_REQUEST,
                            status: 412,
                        })
                    }
                    Err(_) => Err(route_support::unhandled_error()),
                }
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let k = rel_key.to_string();
                let csum = checksum_sha256.map(ToOwned::to_owned);
                let ctype = content_type.to_string();
                let payload = data.to_vec();
                if payload.len() <= S3_SINGLE_PUT_MAX_BYTES {
                    block_on_s3(async move {
                        store
                            .put_if_absent(&k, &payload, csum.as_deref(), &ctype)
                            .await
                    })
                    .map_err(map_s3_error)
                } else {
                    block_on_s3(async move {
                        if let Some(existing) = store.stat(&k).await? {
                            if existing.sha256.as_deref() == Some(digest.as_str())
                                && existing.size == payload.len() as u64
                            {
                                return Ok(TargetPutResult {
                                    key: k,
                                    etag: existing.etag,
                                    size: existing.size,
                                    created: false,
                                    version_id: existing.version_id,
                                    server_date: None,
                                });
                            }
                            return Err(TargetS3Error {
                                kind: TargetS3ErrorKind::PreconditionFailed,
                                status: 412,
                                message: "conditional-create-failed: object already exists"
                                    .to_string(),
                            });
                        }
                        let mut up = store.begin_multipart(&k, &digest).await?;
                        up.expected_size = Some(payload.len() as u64);
                        for (idx, chunk) in payload.chunks(S3_MULTIPART_CHUNK_BYTES).enumerate() {
                            let part_num = (idx + 1) as u32;
                            if let Err(err) =
                                store.upload_part(&mut up, part_num, chunk, None).await
                            {
                                store.abort_multipart(&up).await;
                                return Err(err);
                            }
                        }
                        match store.complete_multipart_if_absent(&up).await {
                            Ok(res) => Ok(res),
                            Err(err) => {
                                store.abort_multipart(&up).await;
                                Err(err)
                            }
                        }
                    })
                    .map_err(map_s3_error)
                }
            }
        }
    }

    pub fn put_bytes_if_match(
        &self,
        rel_key: &str,
        data: &[u8],
        expected_etag: &str,
        checksum_sha256: Option<&str>,
        content_type: &str,
    ) -> Result<TargetPutResult, AppError> {
        let digest = sha256_hex(data);
        if let Some(expected) = checksum_sha256 {
            if digest != expected {
                return Err(AppError {
                    message: "object checksum mismatch before put".to_string(),
                    code: codes::INTERNAL,
                    status: 500,
                });
            }
        }
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                let current = self.stat(rel_key)?;
                if current.as_ref().map(|m| m.etag.as_str()) != Some(expected_etag) {
                    return Err(AppError {
                        message: "conditional-replace-failed: etag mismatch".to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 412,
                    });
                }
                let parent = path.parent().ok_or_else(route_support::unhandled_error)?;
                let name = path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .ok_or_else(route_support::unhandled_error)?;
                let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
                {
                    let mut handle =
                        fs::File::create(&tmp).map_err(|_| route_support::unhandled_error())?;
                    handle
                        .write_all(data)
                        .and_then(|()| handle.flush())
                        .and_then(|()| handle.sync_all())
                        .map_err(|_| route_support::unhandled_error())?;
                }
                let cur2 = self.stat(rel_key)?;
                if cur2.as_ref().map(|m| m.etag.as_str()) != Some(expected_etag) {
                    let _ = fs::remove_file(&tmp);
                    return Err(AppError {
                        message: "conditional-replace-failed: etag mismatch".to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 412,
                    });
                }
                if fs::rename(&tmp, &path).is_err() {
                    let _ = fs::remove_file(&tmp);
                    return Err(route_support::unhandled_error());
                }
                fsync_dir(parent);
                Ok(TargetPutResult {
                    key: rel_key.to_string(),
                    etag: format!("\"{digest}\""),
                    size: data.len() as u64,
                    created: false,
                    version_id: None,
                    server_date: Some(now_iso(None)),
                })
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let k = rel_key.to_string();
                let payload = data.to_vec();
                let exp = expected_etag.to_string();
                let csum = checksum_sha256.map(ToOwned::to_owned);
                let ctype = content_type.to_string();
                block_on_s3(async move {
                    store
                        .put_if_match(&k, &payload, &exp, csum.as_deref(), &ctype)
                        .await
                })
                .map_err(map_s3_error)
            }
        }
    }

    pub fn put_json_if_absent(
        &self,
        rel_key: &str,
        payload: &Value,
    ) -> Result<TargetPutResult, AppError> {
        let mut bytes = dumps_indent_two(payload).into_bytes();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let digest = sha256_hex(&bytes);
        self.put_bytes_if_absent(rel_key, &bytes, Some(&digest), "application/json")
    }

    pub fn put_json_if_match(
        &self,
        rel_key: &str,
        payload: &Value,
        expected_etag: &str,
    ) -> Result<TargetPutResult, AppError> {
        let mut bytes = dumps_indent_two(payload).into_bytes();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let digest = sha256_hex(&bytes);
        self.put_bytes_if_match(
            rel_key,
            &bytes,
            expected_etag,
            Some(&digest),
            "application/json",
        )
    }

    pub fn delete_if_match(
        &self,
        rel_key: &str,
        expected_etag: Option<&str>,
    ) -> Result<bool, AppError> {
        match self {
            Self::Filesystem { root, .. } => {
                let path = Self::fs_path(root, rel_key)?;
                if !path.is_file() {
                    return Ok(false);
                }
                if let Some(exp) = expected_etag {
                    let cur = self.stat(rel_key)?;
                    if cur.as_ref().map(|m| m.etag.as_str()) != Some(exp) {
                        return Err(AppError {
                            message: "conditional-delete-failed: etag mismatch".to_string(),
                            code: codes::INVALID_REQUEST,
                            status: 412,
                        });
                    }
                }
                fs::remove_file(&path).map_err(|_| route_support::unhandled_error())?;
                Ok(true)
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let k = rel_key.to_string();
                let exp = expected_etag.map(ToOwned::to_owned);
                block_on_s3(async move { store.delete_if_match(&k, exp.as_deref()).await })
                    .map_err(map_s3_error)
            }
        }
    }

    pub fn list_objects(
        &self,
        prefix: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<TargetListPage, AppError> {
        match self {
            Self::Filesystem { root, .. } => {
                if !root.is_dir() {
                    return Ok(TargetListPage {
                        objects: Vec::new(),
                        cursor: None,
                    });
                }
                let pfx = prefix.replace('\\', "/").trim_end_matches('/').to_string();
                let mut rels = Vec::new();
                collect_fs_files(root, root, &pfx, &mut rels);
                rels.sort();
                let start = cursor
                    .filter(|s| !s.is_empty())
                    .and_then(|cur| rels.iter().position(|r| r == cur).map(|i| i + 1))
                    .unwrap_or(0);
                let end = (start + limit).min(rels.len());
                let slice = &rels[start..end];
                let mut objects = Vec::with_capacity(slice.len());
                for rel in slice {
                    let full = Self::fs_path(root, rel)?;
                    let bytes = fs::read(&full).unwrap_or_default();
                    let digest = sha256_hex(&bytes);
                    objects.push(TargetObjectMeta {
                        key: rel.clone(),
                        size: bytes.len() as u64,
                        etag: format!("\"{digest}\""),
                        sha256: Some(digest),
                        last_modified: None,
                        version_id: None,
                        provider_sha256: None,
                        provider_checksum_type: None,
                    });
                }
                let next_cursor = if objects.len() == limit && end < rels.len() {
                    objects.last().map(|o| o.key.clone())
                } else {
                    None
                };
                Ok(TargetListPage {
                    objects,
                    cursor: next_cursor,
                })
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                let pfx = prefix.to_string();
                let cur = cursor.map(ToOwned::to_owned);
                block_on_s3(async move { store.list_objects(&pfx, cur.as_deref(), limit).await })
                    .map_err(map_s3_error)
            }
        }
    }

    pub fn list_all_objects(&self, prefix: &str) -> Result<Vec<TargetObjectMeta>, AppError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            let page = self.list_objects(prefix, cursor.as_deref(), 1000)?;
            all.extend(page.objects);
            match page.cursor {
                Some(next) if !next.is_empty() => {
                    if !seen.insert(next.clone()) {
                        return Err(AppError {
                            message: "target object listing cursor did not advance".to_string(),
                            code: codes::INVALID_REQUEST,
                            status: 503,
                        });
                    }
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    pub fn check_liveness(&self) -> Value {
        match self {
            Self::Filesystem { root, .. } => {
                if root.is_dir() {
                    json!({"status": "available", "observedAt": now_iso(None), "latencyMs": 0})
                } else {
                    json!({"status": "unavailable", "observedAt": now_iso(None), "latencyMs": 0, "error": "directory-missing"})
                }
            }
            Self::S3 { store, .. } => {
                let store = store.clone();
                block_on_s3(async move { store.check_liveness().await })
            }
        }
    }

    pub fn probe_capabilities(&self) -> Result<Value, AppError> {
        match self {
            Self::Filesystem { .. } => Ok(json!({
                "status": "READY",
                "scheduledBackupReady": true,
                "capabilities": {"kind": "filesystem", "scheduledBackupReady": true},
                "probedAt": now_iso(None),
            })),
            Self::S3 { store, .. } => {
                let store = store.clone();
                Ok(block_on_s3(async move { store.probe_capabilities().await }))
            }
        }
    }
}

pub fn open_target_store(target_id: &str, write_intent: bool) -> Result<TargetStore, AppError> {
    if target_id == "managed-local" {
        return Ok(TargetStore::Filesystem {
            target_id: "managed-local".to_string(),
            root: crate::data_routes::workspace_root().join(".backups"),
        });
    }
    let record = registered_target(target_id)?;
    let kind = record
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("filesystem");
    if kind == "filesystem" {
        let path_str = record.get("path").and_then(Value::as_str).unwrap_or("");
        let root = PathBuf::from(path_str);
        verify_registered_target_ready_readonly(target_id, &root, &record).map_err(|msg| {
            AppError {
                message: msg,
                code: codes::INVALID_REQUEST,
                status: 409,
            }
        })?;
        return Ok(TargetStore::Filesystem {
            target_id: target_id.to_string(),
            root,
        });
    }
    if kind == "s3" {
        let s3_store = TargetS3Store::open_from_record(&record).map_err(map_s3_error)?;
        let store = TargetStore::S3 {
            target_id: target_id.to_string(),
            store: s3_store,
        };
        if write_intent {
            let ready = record
                .get("lastProbe")
                .and_then(Value::as_object)
                .and_then(|p| p.get("scheduledBackupReady"))
                .is_some_and(python_truthy);
            if !ready {
                let probe = store.probe_capabilities()?;
                if !probe.get("scheduledBackupReady").is_some_and(python_truthy) {
                    return Err(AppError {
                        message: "unsupported-conditional-target: conditional writes unavailable"
                            .to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 503,
                    });
                }
            }
        }
        return Ok(store);
    }
    if kind == "webdav" {
        return Err(AppError {
            message: "WebDAV targets are reserved but not GA in 4.4.6".to_string(),
            code: codes::INVALID_REQUEST,
            status: 501,
        });
    }
    Err(AppError::invalid_payload(format!(
        "unsupported target kind: {kind}"
    )))
}

// --- Catalog State & Event Chain over TargetStore ---------------------------

pub fn load_store_entries(store: &TargetStore) -> Result<Vec<Value>, AppError> {
    if let Some(root) = store.filesystem_root() {
        return Ok(read_entries(root)?.into_iter().map(Value::Object).collect());
    }
    let head = store.read_json("catalog/head.json")?.unwrap_or(json!({}));
    let mut entries: Vec<Value> = Vec::new();
    let snapshot_hash = head
        .get("snapshotHash")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !snapshot_hash.is_empty() {
        if let Some(snapshot) =
            store.read_json(&format!("catalog/snapshots/{snapshot_hash}.json"))?
        {
            if let Some(arr) = snapshot.get("entries").and_then(Value::as_array) {
                for item in arr {
                    if item.is_object() {
                        entries.push(item.clone());
                    }
                }
            }
        }
    }
    let previous = entries
        .last()
        .and_then(|e| e.get("entryHash"))
        .and_then(Value::as_str)
        .unwrap_or(GENESIS_HASH)
        .to_string();
    let tip = head
        .get("headHash")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&previous)
        .to_string();

    if (!tip.is_empty() && tip != previous) || entries.is_empty() {
        let mut by_prev: HashMap<String, Vec<Value>> = HashMap::new();
        for meta in store.list_all_objects("events/")? {
            if !meta.key.ends_with(".json") {
                continue;
            }
            if let Some(entry) = store.read_json(&meta.key)? {
                let hash_ok = entry
                    .get("entryHash")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if hash_ok {
                    let prev = entry
                        .get("previousEntryHash")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    by_prev.entry(prev).or_default().push(entry);
                }
            }
        }
        for group in by_prev.values_mut() {
            group.sort_by(|a, b| {
                a.get("entryHash")
                    .and_then(Value::as_str)
                    .cmp(&b.get("entryHash").and_then(Value::as_str))
            });
        }
        let mut head_hash = if entries.is_empty() {
            GENESIS_HASH.to_string()
        } else {
            previous
        };
        let stop_at_tip = !entries.is_empty();
        loop {
            let Some(nxt) = by_prev.get(&head_hash).and_then(|v| v.first()).cloned() else {
                break;
            };
            let next_hash = nxt
                .get("entryHash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            entries.push(nxt);
            head_hash = next_hash;
            if stop_at_tip && head_hash == tip {
                break;
            }
        }
    }
    Ok(entries)
}

pub fn fold_catalog_entries(entries: &[Value]) -> Result<Map<String, Value>, AppError> {
    let mut state: Map<String, Value> = Map::new();
    for entry in entries {
        let payload_val = entry
            .get("payload")
            .filter(|v| python_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let Some(payload) = payload_val.as_object() else {
            return Err(route_support::unhandled_error());
        };
        let backup_id = payload
            .get("backupId")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_default();
        let entry_type = entry
            .get("type")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_default();
        if entry_type == "receipt" {
            let mut record = payload.clone();
            record.insert("pinned".into(), Value::Bool(false));
            record.insert("ciphertextScrubbedAt".into(), Value::Null);
            record.insert("scrubOk".into(), Value::Null);
            record.insert("userUnlockVerifiedAt".into(), Value::Null);
            record.insert("trashed".into(), Value::Bool(false));
            record.insert("deleted".into(), Value::Bool(false));
            state.insert(backup_id, Value::Object(record));
            continue;
        }
        let Some(Value::Object(record)) = state.get_mut(&backup_id) else {
            continue;
        };
        match entry_type.as_str() {
            "pin" => {
                record.insert(
                    "pinned".into(),
                    Value::Bool(python_truthy(payload.get("pinned").unwrap_or(&Value::Null))),
                );
            }
            "scrub" => {
                record.insert(
                    "ciphertextScrubbedAt".into(),
                    payload.get("scrubbedAt").cloned().unwrap_or(Value::Null),
                );
                record.insert(
                    "scrubOk".into(),
                    Value::Bool(python_truthy(payload.get("ok").unwrap_or(&Value::Null))),
                );
            }
            "unlock-verified" => {
                record.insert(
                    "userUnlockVerifiedAt".into(),
                    payload
                        .get("userUnlockVerifiedAt")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "trash" => {
                record.insert("trashed".into(), Value::Bool(true));
                record.insert(
                    "trashedAt".into(),
                    payload.get("trashedAt").cloned().unwrap_or(Value::Null),
                );
            }
            "restore-trash" => {
                record.insert("trashed".into(), Value::Bool(false));
                record.shift_remove("trashedAt");
            }
            "delete" => {
                record.insert("deleted".into(), Value::Bool(true));
                record.insert(
                    "deletedAt".into(),
                    payload.get("deletedAt").cloned().unwrap_or(Value::Null),
                );
            }
            _ => {}
        }
    }
    Ok(state)
}

pub fn catalog_state_store(store: &TargetStore) -> Result<Map<String, Value>, AppError> {
    if let Some(root) = store.filesystem_root() {
        return catalog_state(root);
    }
    let entries = load_store_entries(store)?;
    fold_catalog_entries(&entries)
}

pub fn append_catalog_entry_store(
    store: &TargetStore,
    entry_type: &str,
    payload: &Value,
    writer: &mut TargetWriterGuard,
    recorded_at: &str,
) -> Result<Value, AppError> {
    if let (Some(root), Some(fs_lease)) = (store.filesystem_root(), writer.fs_lease()) {
        return append_catalog_entry(root, entry_type, payload, fs_lease, recorded_at);
    }
    writer.assert_owned()?;
    let mut entries = load_store_entries(store)?;
    let head = entries
        .last()
        .and_then(|e| e.get("entryHash"))
        .and_then(Value::as_str)
        .unwrap_or(GENESIS_HASH)
        .to_string();
    let generation = target_generation_store(store);
    let hash = entry_hash(entry_type, payload, &head);
    let entry = json!({
        "schemaVersion": CATALOG_V2_SCHEMA_VERSION,
        "type": entry_type,
        "payload": payload,
        "previousEntryHash": head,
        "entryHash": hash,
        "recordedAt": recorded_at,
        "targetGeneration": generation,
        "writerFencingToken": writer.fencing_token(),
    });
    writer.assert_owned()?;
    let ev_key = format!("events/{}/{hash}.json", &hash[..2]);
    store.put_json_if_absent(&ev_key, &entry)?;
    entries.push(entry.clone());

    let mut snapshot_hash = String::new();
    if entries.len() % SNAPSHOT_EVENT_INTERVAL == 0 || entries.len() == 1 {
        let folded = fold_catalog_entries(&entries)?;
        let snapshot = json!({
            "schemaVersion": CATALOG_V2_SCHEMA_VERSION,
            "headHash": hash,
            "targetGeneration": generation,
            "eventCount": entries.len(),
            "entries": entries,
            "backups": Value::Object(folded),
        });
        let raw = dumps_compact(&snapshot);
        snapshot_hash = sha256_hex(raw.as_bytes());
        let snap_key = format!("catalog/snapshots/{snapshot_hash}.json");
        store.put_json_if_absent(&snap_key, &snapshot)?;
    }

    let prev_snap_hash = if snapshot_hash.is_empty() {
        store
            .read_json("catalog/head.json")?
            .and_then(|h| {
                h.get("snapshotHash")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default()
    } else {
        snapshot_hash
    };
    let head_payload = json!({
        "schemaVersion": CATALOG_V2_SCHEMA_VERSION,
        "headHash": hash,
        "targetGeneration": generation,
        "eventCount": entries.len(),
        "snapshotHash": prev_snap_hash,
        "updatedAt": recorded_at,
    });
    match store.stat("catalog/head.json")? {
        None => {
            store.put_json_if_absent("catalog/head.json", &head_payload)?;
        }
        Some(meta) => {
            if let Err(err) =
                store.put_json_if_match("catalog/head.json", &head_payload, &meta.etag)
            {
                if err.status == 409 || err.status == 412 {
                    return Err(AppError {
                        message: "catalog-head-cas-failed: catalog head moved since the precondition snapshot".to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 409,
                    });
                }
                return Err(err);
            }
        }
    }
    Ok(entry)
}

// --- Commit Markers & Target Head over TargetStore --------------------------

pub fn read_commit_markers_store(store: &TargetStore) -> Vec<CommitMarker> {
    if let Some(root) = store.filesystem_root() {
        return read_commit_markers(root);
    }
    let Ok(metas) = store.list_all_objects("commits/") else {
        return Vec::new();
    };
    let mut keys: Vec<String> = metas
        .into_iter()
        .map(|m| m.key)
        .filter(|k| k.ends_with(".json"))
        .collect();
    keys.sort();
    let mut markers = Vec::with_capacity(keys.len());
    for key in keys {
        let Ok(Some(document)) = store.read_json(&key) else {
            continue;
        };
        if !document.is_object() {
            continue;
        }
        if !document.get("commitHash").is_some_and(python_truthy) {
            continue;
        }
        markers.push(CommitMarker {
            relative_path: key,
            document,
        });
    }
    markers
}

pub fn latest_commit_store(store: &TargetStore) -> Option<CommitMarker> {
    if let Some(root) = store.filesystem_root() {
        return latest_commit(root);
    }
    let mut best: Option<CommitMarker> = None;
    for marker in read_commit_markers_store(store) {
        match &best {
            Some(current) if current.generation() >= marker.generation() => {}
            _ => best = Some(marker),
        }
    }
    best
}

pub fn target_generation_store(store: &TargetStore) -> i64 {
    if let Some(root) = store.filesystem_root() {
        return target_generation(root);
    }
    latest_commit_store(store)
        .map(|m| m.generation())
        .unwrap_or(0)
}

pub fn previous_commit_hash_store(store: &TargetStore) -> String {
    if let Some(root) = store.filesystem_root() {
        return previous_commit_hash(root);
    }
    match latest_commit_store(store) {
        Some(m) => m.commit_hash(),
        None => GENESIS_COMMIT_HASH.to_string(),
    }
}

pub fn record_remote_target_head_store(
    store: &TargetStore,
    generation: i64,
    commit_hash: &str,
) -> Result<(), AppError> {
    if store.filesystem_root().is_some() {
        return Ok(());
    }
    let mut current = store
        .read_json("control/head.json")?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("schemaVersion".into(), json!(1));
            m.insert("targetGeneration".into(), json!(0));
            m.insert(
                "latestCommitHash".into(),
                Value::String(GENESIS_COMMIT_HASH.to_string()),
            );
            m.insert("incarnationId".into(), Value::String(String::new()));
            m
        });
    current.insert("schemaVersion".into(), json!(1));
    current.insert("targetGeneration".into(), json!(generation));
    current.insert(
        "latestCommitHash".into(),
        Value::String(commit_hash.to_string()),
    );
    let payload = Value::Object(current);
    match store.stat("control/head.json")? {
        None => {
            let _ = store.put_json_if_absent("control/head.json", &payload)?;
        }
        Some(meta) => {
            let _ = store.put_json_if_match("control/head.json", &payload, &meta.etag);
        }
    }
    Ok(())
}

// --- Target Writer Lease over TargetStore -----------------------------------

pub struct TargetWriterGuard {
    inner: WriterLeaseKind,
}

enum WriterLeaseKind {
    Filesystem(TargetWriterLease),
    S3(S3WriterLease),
}

struct S3WriterLease {
    store: TargetStore,
    target_id: String,
    owner_run_id: String,
    owner_instance_id: String,
    fencing_token: i64,
    lease_seconds: i64,
    acquired: bool,
    etag: Option<String>,
    server_skew_secs: i64,
}

impl S3WriterLease {
    fn now(&self) -> DateTime<Utc> {
        Utc::now() + ChronoDuration::seconds(self.server_skew_secs)
    }

    fn payload(&self, acquired_at: DateTime<Utc>) -> Value {
        let expires_at = acquired_at + ChronoDuration::seconds(self.lease_seconds);
        json!({
            "schemaVersion": 1,
            "targetId": self.target_id,
            "ownerRunId": self.owner_run_id,
            "ownerInstanceId": self.owner_instance_id,
            "fencingToken": self.fencing_token,
            "acquiredAt": format_utc_iso(acquired_at),
            "expiresAt": format_utc_iso(expires_at),
        })
    }

    fn note_server_date(&mut self, server_date: Option<&str>) {
        let Some(raw) = server_date else {
            return;
        };
        let parsed = parse_http_date_to_utc_iso(raw)
            .and_then(|iso| parse_iso(&iso, "serverDate").ok())
            .or_else(|| parse_iso(raw, "serverDate").ok());
        let Some(server) = parsed else {
            return;
        };
        let local = Utc::now();
        let diff = (server - local).num_seconds();
        if diff > 0 {
            self.server_skew_secs = diff;
        } else {
            self.server_skew_secs = diff - CLOCK_SKEW_SAFETY_SECONDS;
        }
    }

    fn expired(payload: &Value, now: DateTime<Utc>) -> bool {
        let exp = payload
            .get("expiresAt")
            .and_then(Value::as_str)
            .unwrap_or("");
        exp < format_utc_iso(now).as_str()
    }

    fn same_run_takeover_allowed(&self, payload: &Value) -> bool {
        let run = payload
            .get("ownerRunId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tok = payload
            .get("fencingToken")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        run == self.owner_run_id && tok < self.fencing_token
    }

    fn read(&mut self) -> Result<Option<Value>, AppError> {
        let data = self.store.read_json("control/writer.json")?;
        let meta = self.store.stat("control/writer.json")?;
        self.etag = meta.map(|m| m.etag);
        Ok(data)
    }

    fn reconcile_after_server_date(&mut self, written_at: DateTime<Utc>) {
        let reconciled = self.now();
        if (reconciled - written_at).num_seconds().abs() <= CLOCK_SKEW_SAFETY_SECONDS {
            return;
        }
        let Some(etag) = self.etag.clone() else {
            return;
        };
        let payload = self.payload(reconciled);
        if let Ok(res) = self
            .store
            .put_json_if_match("control/writer.json", &payload, &etag)
        {
            self.etag = Some(res.etag);
        }
    }

    fn acquire(&mut self) -> Result<(), AppError> {
        let key = "control/writer.json";
        for _ in 0..8 {
            let now = self.now();
            let payload = self.payload(now);
            match self.store.put_json_if_absent(key, &payload) {
                Ok(res) => {
                    self.etag = Some(res.etag);
                    self.note_server_date(res.server_date.as_deref());
                    self.reconcile_after_server_date(now);
                    self.acquired = true;
                    return Ok(());
                }
                Err(err) if err.status == 409 || err.status == 412 => {}
                Err(err) => return Err(err),
            }
            let existing = self.store.read_json(key)?;
            let meta = self.store.stat(key)?;
            if let Some(ref ex) = existing {
                let same_run = self.same_run_takeover_allowed(ex);
                if !Self::expired(ex, now) && !same_run {
                    return Err(AppError {
                        message: "Target writer is busy with another run".to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 423,
                    });
                }
                if ex.get("fencingToken").and_then(Value::as_i64).unwrap_or(0) >= self.fencing_token
                {
                    return Err(AppError {
                        message: "Target writer is held by a newer or equal fencing token"
                            .to_string(),
                        code: codes::INVALID_REQUEST,
                        status: 423,
                    });
                }
            } else {
                continue;
            }
            let Some(m) = meta else {
                continue;
            };
            let res = match self.store.put_json_if_match(key, &payload, &m.etag) {
                Ok(r) => r,
                Err(err) if err.status == 409 || err.status == 412 => continue,
                Err(err) => return Err(err),
            };
            self.etag = Some(res.etag);
            self.note_server_date(res.server_date.as_deref());
            self.reconcile_after_server_date(now);
            if let Some(confirmed) = self.store.read_json(key)? {
                let run_ok = confirmed.get("ownerRunId").and_then(Value::as_str)
                    == Some(self.owner_run_id.as_str());
                let tok_ok = confirmed.get("fencingToken").and_then(Value::as_i64)
                    == Some(self.fencing_token);
                if run_ok && tok_ok && !Self::expired(&confirmed, self.now()) {
                    self.acquired = true;
                    return Ok(());
                }
            }
        }
        Err(AppError {
            message: "Target writer is busy with another run".to_string(),
            code: codes::INVALID_REQUEST,
            status: 423,
        })
    }

    fn assert_owned(&mut self) -> Result<(), AppError> {
        let Some(existing) = self.read()? else {
            return Err(AppError {
                message: "Target writer lease lost: writer.json is missing or unreadable"
                    .to_string(),
                code: codes::INVALID_REQUEST,
                status: 409,
            });
        };
        let run_ok =
            existing.get("ownerRunId").and_then(Value::as_str) == Some(self.owner_run_id.as_str());
        let inst_ok = existing.get("ownerInstanceId").and_then(Value::as_str)
            == Some(self.owner_instance_id.as_str());
        let tok_ok =
            existing.get("fencingToken").and_then(Value::as_i64) == Some(self.fencing_token);
        if !run_ok || !inst_ok || !tok_ok {
            return Err(AppError {
                message: "Target writer lease lost to another writer".to_string(),
                code: codes::INVALID_REQUEST,
                status: 409,
            });
        }
        if Self::expired(&existing, self.now()) {
            return Err(AppError {
                message: "Target writer lease expired".to_string(),
                code: codes::INVALID_REQUEST,
                status: 409,
            });
        }
        Ok(())
    }

    fn renew(&mut self) -> Result<(), AppError> {
        self.assert_owned()?;
        let Some(etag) = self.etag.clone() else {
            return Err(AppError {
                message: "Target writer lease lost: missing etag".to_string(),
                code: codes::INVALID_REQUEST,
                status: 409,
            });
        };
        let payload = self.payload(self.now());
        let res = self
            .store
            .put_json_if_match("control/writer.json", &payload, &etag)?;
        self.etag = Some(res.etag);
        self.note_server_date(res.server_date.as_deref());
        self.assert_owned()
    }

    fn release(&mut self) {
        if !self.acquired {
            return;
        }
        if let Ok(Some(existing)) = self.read() {
            let run_ok = existing.get("ownerRunId").and_then(Value::as_str)
                == Some(self.owner_run_id.as_str());
            let tok_ok =
                existing.get("fencingToken").and_then(Value::as_i64) == Some(self.fencing_token);
            if run_ok && tok_ok {
                let _ = self
                    .store
                    .delete_if_match("control/writer.json", self.etag.as_deref());
            }
        }
        self.acquired = false;
        self.etag = None;
    }
}

impl TargetWriterGuard {
    pub fn acquire_adhoc(store: &TargetStore) -> Result<Self, AppError> {
        if let Some(root) = store.filesystem_root() {
            let lease = acquire_target_writer(root, store.target_id())?;
            return Ok(Self {
                inner: WriterLeaseKind::Filesystem(lease),
            });
        }
        let instance_id = instance_id_from_environment();
        let hex16 = SystemEntropy.new_id()?;
        let run_id = format!("adhoc-{}", hex16.chars().take(12).collect::<String>());
        let floor = read_scheduler_fencing_floor();
        let expired_floor = store
            .read_json("control/writer.json")
            .ok()
            .flatten()
            .and_then(|v| v.get("fencingToken").and_then(Value::as_i64))
            .unwrap_or(0);
        let now_tok = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(1);
        let token = floor.max(expired_floor).saturating_add(1).max(now_tok);
        let mut s3_lease = S3WriterLease {
            store: store.clone(),
            target_id: store.target_id().to_string(),
            owner_run_id: run_id,
            owner_instance_id: instance_id,
            fencing_token: token,
            lease_seconds: S3_WRITER_LEASE_SECONDS,
            acquired: false,
            etag: None,
            server_skew_secs: 0,
        };
        s3_lease.acquire()?;
        Ok(Self {
            inner: WriterLeaseKind::S3(s3_lease),
        })
    }

    pub fn acquire_for_run(
        store: &TargetStore,
        owner_run_id: String,
        owner_instance_id: String,
        fencing_token: i64,
    ) -> Result<Self, AppError> {
        if let Some(root) = store.filesystem_root() {
            fs::create_dir_all(root).map_err(|_| route_support::unhandled_error())?;
            let mut lease = TargetWriterLease::new(
                root,
                store.target_id(),
                owner_run_id,
                owner_instance_id,
                fencing_token,
            );
            lease.acquire()?;
            return Ok(Self {
                inner: WriterLeaseKind::Filesystem(lease),
            });
        }
        let mut s3_lease = S3WriterLease {
            store: store.clone(),
            target_id: store.target_id().to_string(),
            owner_run_id,
            owner_instance_id,
            fencing_token,
            lease_seconds: S3_WRITER_LEASE_SECONDS,
            acquired: false,
            etag: None,
            server_skew_secs: 0,
        };
        s3_lease.acquire()?;
        Ok(Self {
            inner: WriterLeaseKind::S3(s3_lease),
        })
    }

    pub fn fs_lease(&self) -> Option<&TargetWriterLease> {
        match &self.inner {
            WriterLeaseKind::Filesystem(l) => Some(l),
            WriterLeaseKind::S3(_) => None,
        }
    }

    pub fn fencing_token(&self) -> i64 {
        match &self.inner {
            WriterLeaseKind::Filesystem(l) => l.fencing_token(),
            WriterLeaseKind::S3(l) => l.fencing_token,
        }
    }

    pub fn assert_owned(&mut self) -> Result<(), AppError> {
        match &mut self.inner {
            WriterLeaseKind::Filesystem(l) => l.assert_owned(),
            WriterLeaseKind::S3(l) => l.assert_owned(),
        }
    }

    pub fn renew(&mut self) -> Result<(), AppError> {
        match &mut self.inner {
            WriterLeaseKind::Filesystem(l) => l.renew(),
            WriterLeaseKind::S3(l) => l.renew(),
        }
    }

    pub fn release(&mut self) {
        match &mut self.inner {
            WriterLeaseKind::Filesystem(l) => l.release(),
            WriterLeaseKind::S3(l) => l.release(),
        }
    }
}

impl Drop for TargetWriterGuard {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn measure_s3_object_inventory(store: &TargetStore) -> Result<(u64, u64, u64), AppError> {
    let mut object_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut control_plane_bytes: u64 = 0;
    let items = store.list_all_objects("")?;
    for item in items {
        object_count += 1;
        if object_count > 1_000_000 {
            return Err(AppError {
                message: "S3 capacity inventory exceeds the exact probe limit".to_string(),
                code: codes::INVALID_REQUEST,
                status: 503,
            });
        }
        total_bytes = total_bytes.saturating_add(item.size);
        if !item.key.starts_with("objects/") && !item.key.starts_with("ciphertext/") {
            control_plane_bytes = control_plane_bytes.saturating_add(item.size);
        }
    }
    Ok((object_count, total_bytes, control_plane_bytes))
}

fn collect_fs_files(root: &Path, dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            collect_fs_files(root, &path, prefix, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let posix = rel.to_string_lossy().replace('\\', "/");
                if prefix.is_empty() || posix == prefix || posix.starts_with(&format!("{prefix}/"))
                {
                    out.push(posix);
                }
            }
        }
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn format_utc_iso(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn object_rel_key(digest: &str) -> String {
    let prefix: String = digest.chars().take(2).collect();
    format!("objects/sha256/{prefix}/{digest}.age")
}

pub fn receipt_rel_key(backup_id: &str) -> String {
    format!("receipts/{backup_id}.json")
}

pub fn commit_slot_digest(schedule_slot: &str) -> String {
    sha256_hex(schedule_slot.as_bytes())
}

pub fn commit_marker_rel_key(policy_id: &str, schedule_slot: &str) -> String {
    format!(
        "commits/{policy_id}/{}.json",
        commit_slot_digest(schedule_slot)
    )
}

pub fn catalog_head_hash_store(store: &TargetStore) -> Result<String, AppError> {
    let entries = load_store_entries(store)?;
    Ok(entries
        .last()
        .and_then(|entry| entry.get("entryHash"))
        .filter(|v| python_truthy(v))
        .map(value_str)
        .unwrap_or_else(|| GENESIS_HASH.to_string()))
}

pub fn list_backups_store(
    store: &TargetStore,
    policy_id: Option<&str>,
) -> Result<Vec<Value>, AppError> {
    let state = catalog_state_store(store)?;
    let records = state_sorted(&state);
    let mut result = Vec::with_capacity(records.len());
    for record in records {
        if python_truthy(record.get("deleted").unwrap_or(&Value::Null)) {
            continue;
        }
        if let Some(pid) = policy_id {
            if record.get("policyId") != Some(&Value::String(pid.to_string())) {
                continue;
            }
        }
        result.push(record);
    }
    Ok(result)
}

pub fn inspect_store_age_header(store: &TargetStore, rel_key: &str) -> Result<bool, String> {
    if let Some(root) = store.filesystem_root() {
        let path = TargetStore::fs_path(root, rel_key).map_err(|e| e.message)?;
        let is_symlink = fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !path.is_file() || is_symlink {
            return Err("missing or symlink object".to_string());
        }
        return inspect_age_file_header(&path);
    }
    let prefix = store
        .get_bytes(rel_key, Some(0), Some(16_384))
        .map_err(|e| e.message)?
        .ok_or_else(|| "missing object".to_string())?;
    match inspect_age_bytes_header(&prefix) {
        Ok(ok) => Ok(ok),
        Err(_) if prefix.len() == 16_384 => {
            let full = store
                .get_bytes(rel_key, None, None)
                .map_err(|e| e.message)?
                .ok_or_else(|| "missing object".to_string())?;
            inspect_age_bytes_header(&full)
        }
        Err(err) => Err(err),
    }
}

pub fn object_digests_for_record(record: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    if is_object_set(record) {
        if let Ok(inv) = committed_object_inventory(record) {
            for item in inv {
                if !item.digest.is_empty() {
                    out.insert(item.digest);
                }
            }
        }
    } else if let Some(d) = record
        .get("objectDigest")
        .or_else(|| record.get("ciphertextSha256"))
        .filter(|v| python_truthy(v))
        .map(value_str)
    {
        if d.len() == 64 {
            out.insert(d);
        }
    }
    out
}

pub fn restore_hold_digests_store(store: &TargetStore, now: DateTime<Utc>) -> HashSet<String> {
    let mut digests = HashSet::new();
    let hold_grace = ChronoDuration::hours(24);
    for prefix in ["holds/restore/", "holds/repair/", "holds/protection/"] {
        let Ok(metas) = store.list_all_objects(prefix) else {
            continue;
        };
        for meta in metas {
            if !meta.key.ends_with(".json") {
                continue;
            }
            let Ok(Some(data)) = store.read_json(&meta.key) else {
                continue;
            };
            let Some(obj) = data.as_object() else {
                continue;
            };
            if let Some(exp_str) = obj.get("expiresAt").and_then(Value::as_str) {
                if let Ok(exp) = parse_iso(exp_str, "expiresAt") {
                    if now > exp + hold_grace {
                        continue;
                    }
                }
            }
            if let Some(d) = obj
                .get("objectDigest")
                .or_else(|| obj.get("objectSetDigest"))
                .filter(|v| python_truthy(v))
                .map(value_str)
            {
                if d.len() == 64 {
                    digests.insert(d);
                }
            }
            if let Some(items) = obj.get("objects").and_then(Value::as_array) {
                for item in items {
                    if let Some(cd) = item
                        .as_object()
                        .and_then(|m| m.get("digest"))
                        .filter(|v| python_truthy(v))
                        .map(value_str)
                    {
                        if cd.len() == 64 {
                            digests.insert(cd);
                        }
                    }
                }
            }
        }
    }
    digests
}

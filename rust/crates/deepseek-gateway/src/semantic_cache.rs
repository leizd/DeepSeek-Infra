//! Native semantic response cache backed by `.semantic-cache/cache.sqlite3`.
//!
//! Mirrors `deepseek_infra/infra/gateway/semantic_cache.py` under
//! `DEEPSEEK_RUNTIME_MODE=python_disabled`. In any Python-owned mode, `lookup`
//! and `store` are no-ops and never create or touch `.semantic-cache/`.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use deepseek_policy::attachment_context::hash_text_embedding;
use deepseek_policy::core_utils::{latest_user_query, python_truthy, round_six};
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::python_json::{dumps_compact, value_str};
use deepseek_policy::request_shaping::count_payload_attachments;
use deepseek_rag::vector::similarity;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::native_embeddings::PROVIDER_NAME;
use crate::rag_action_routes::blake2b_hex;
use crate::semantic_cache_routes::SemanticCacheSettings;

const CACHE_TABLE: &str = "semantic_cache_items";
const EMBEDDING_FORMAT_F64LE_V1: &str = "f64le-v1";
const MAX_EMBEDDING_DIMENSIONS: usize = 4_096;
const LOW_QUALITY_MARKERS: [&str; 3] = [
    "综合阶段没有返回正文",
    "重新综合最终回答",
    "本轮搜索次数已达上限",
];

const MIGRATION_COLUMNS: [(&str, &str); 7] = [
    ("cache_version", "TEXT NOT NULL DEFAULT ''"),
    ("scope", "TEXT NOT NULL DEFAULT 'global'"),
    ("quality_score", "REAL NOT NULL DEFAULT 0"),
    ("query_text", "TEXT NOT NULL DEFAULT ''"),
    ("embedding_blob", "BLOB"),
    ("embedding_dimensions", "INTEGER NOT NULL DEFAULT 0"),
    ("embedding_format", "TEXT NOT NULL DEFAULT ''"),
];

pub(crate) struct CacheHit {
    pub id: String,
    pub model: String,
    pub content: String,
    pub reasoning: String,
    pub usage: Value,
}

pub(crate) struct CacheLookupOutcome {
    pub diagnostics: Value,
    pub hit: Option<CacheHit>,
}

struct CandidateRow {
    cache_id: String,
    prompt_hash: String,
    embedding_json: String,
    embedding_blob: Option<Vec<u8>>,
    embedding_dimensions: i64,
    embedding_format: String,
    response_json: String,
    usage_json: String,
    updated_at: i64,
    hit_count: i64,
    quality_score: f64,
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn skip_reason(settings: &SemanticCacheSettings, payload: &Value, body: &Value) -> &'static str {
    if !settings.enabled {
        return "disabled";
    }
    if payload.get("semanticCacheEnabled") == Some(&Value::Bool(false)) {
        return "request_disabled";
    }
    if !settings.cache_attachments && count_payload_attachments(payload.get("messages")) > 0 {
        return "attachments";
    }
    if payload.get("searchEnabled") == Some(&Value::Bool(true)) {
        return "search_enabled";
    }
    if body.get("tools").is_some_and(python_truthy) {
        return "tools_enabled";
    }
    if let Some(tool_choice) = body.get("tool_choice") {
        if python_truthy(tool_choice) && value_str(tool_choice) != "none" {
            return "tool_choice_enabled";
        }
    }
    ""
}

fn prompt_text_for_body(body: &Value) -> String {
    let prompt = json!({
        "model": body.get("model").unwrap_or(&Value::Null),
        "temperature": body.get("temperature").unwrap_or(&Value::Null),
        "top_p": body.get("top_p").unwrap_or(&Value::Null),
        "reasoning_effort": body.get("reasoning_effort").unwrap_or(&Value::Null),
        "thinking": body.get("thinking").unwrap_or(&Value::Null),
        "messages": body.get("messages").cloned().unwrap_or_else(|| json!([])),
    });
    dumps_compact(&prompt)
}

fn embedding_input<'a>(
    settings: &SemanticCacheSettings,
    body: &'a Value,
    prompt_text: &'a str,
    scope: &str,
) -> Result<(&'a str, String), &'static str> {
    if settings.provider != PROVIDER_NAME {
        return Ok((prompt_text, scope.to_string()));
    }
    if settings.native_embeddings.is_none() {
        return Err("embedding_unavailable");
    }
    let messages = body["messages"]
        .as_array()
        .ok_or("embedding_context_unsupported")?;
    let (user_index, last_user) = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, turn)| turn["role"] != "system")
        .filter(|(_, turn)| turn["role"] == "user")
        .ok_or("embedding_context_unsupported")?;
    let text = last_user["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or("embedding_context_unsupported")?;
    if deepseek_policy::search::should_search_for_query(text, &Value::Null) {
        return Err("fresh_query");
    }

    // Compare rephrasings only within the same instructions and prior turns.
    let mut context = body
        .as_object()
        .ok_or("embedding_context_unsupported")?
        .clone();
    context.remove("stream");
    context.remove("stream_options");
    let context_messages = context.get_mut("messages").expect("validated messages");
    context_messages[user_index]["content"] = Value::Null;
    if let Some(tail) = context_messages
        .as_array_mut()
        .and_then(|turns| turns.last_mut())
    {
        let clock = tail["content"].as_str().and_then(bucket_ambient_clock);
        if let Some(clock) = clock.filter(|_| tail["role"] == "system") {
            tail["content"] = json!(clock);
        }
    }
    let context_digest = blake2b_hex(dumps_compact(&Value::Object(context)).as_bytes(), 16);
    Ok((text, format!("{scope}:{context_digest}")))
}

fn bucket_ambient_clock(context: &str) -> Option<String> {
    let prefix = format!(
        "{}\n\n{}\n",
        deepseek_policy::context_taint::PER_TURN_CONTEXT_MARKER,
        deepseek_policy::dynamic_context::CURRENT_TIME_CONTEXT_HEADER,
    );
    let (local, rest) = context.strip_prefix(&prefix)?.split_once('\n')?;
    let (utc, rest) = rest.split_once('\n')?;
    let local = clock_hour(local, "Local time: ")?;
    let utc = clock_hour(utc, "UTC time: ")?;
    // Keep the deployment time zone and hour, and leave other dynamic context intact.
    Some(format!("{prefix}{local}\n{utc}\n{rest}"))
}

fn clock_hour(line: &str, label: &str) -> Option<String> {
    let timestamp = line.strip_prefix(label)?;
    let hour = timestamp.get(..13)?;
    let zone = timestamp.get(19..)?;
    (timestamp.as_bytes().get(10) == Some(&b'T')).then(|| format!("{label}{hour}:00:00{zone}"))
}

fn cache_vector(
    settings: &SemanticCacheSettings,
    text: &str,
    dimensions: usize,
) -> Result<Vec<f64>, &'static str> {
    match &settings.native_embeddings {
        Some(embedding) => embedding
            .embed(&[text])
            .map(|mut vectors| vectors.remove(0)),
        None => Ok(hash_text_embedding(text, dimensions)),
    }
}

fn scope_for(payload: &Value) -> String {
    if let Some(raw) = payload.get("memoryScope").filter(|v| python_truthy(v)) {
        let trimmed = value_str(raw).trim().to_string();
        if !trimmed.is_empty() {
            return trimmed.chars().take(120).collect();
        }
    }
    let project_raw = payload
        .get("projectId")
        .filter(|v| python_truthy(v))
        .or_else(|| payload.get("activeProjectId").filter(|v| python_truthy(v)));
    if let Some(raw) = project_raw {
        let trimmed = value_str(raw).trim().to_string();
        if !trimmed.is_empty() {
            return format!("project:{trimmed}").chars().take(120).collect();
        }
    }
    "global".to_string()
}

fn query_text_for(payload: &Value) -> String {
    latest_user_query(payload).chars().take(500).collect()
}

fn quality_score(content: &str) -> f64 {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if LOW_QUALITY_MARKERS
        .iter()
        .any(|marker| trimmed.contains(marker))
        || trimmed.chars().count() < 4
    {
        return 0.1;
    }
    let raw = 0.4 + (trimmed.chars().count() as f64 / 400.0).min(1.0) * 0.6;
    (raw * 1000.0).round_ties_even() / 1000.0
}

fn round_similarity(value: f64) -> f64 {
    (value * 10_000.0).round_ties_even() / 10_000.0
}

fn not_expired(updated_at: i64, ttl_seconds: i64, now: i64) -> bool {
    ttl_seconds <= 0 || updated_at <= 0 || (now - updated_at) <= ttl_seconds
}

fn base_diagnostics(settings: &SemanticCacheSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "checked": false,
        "hit": false,
        "threshold": settings.threshold,
        "similarity": 0.0,
        "skippedReason": "",
        "cacheId": "",
        "embeddingStorage": "json",
        "blobCandidates": 0,
        "legacyCandidates": 0,
        "invalidBlobCandidates": 0,
    })
}

pub(crate) fn merge_diagnostics(current: Option<&Value>, update: &Value) -> Value {
    let mut merged: Map<String, Value> = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(extra) = update.as_object() {
        for (key, value) in extra {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

fn open_rw_db(root: &Path) -> Result<Connection, String> {
    let dir = root.join(".semantic-cache");
    fs::create_dir_all(&dir).map_err(|err| format!("semantic cache dir failed: {err}"))?;
    let conn = Connection::open(dir.join("cache.sqlite3"))
        .map_err(|err| format!("semantic cache open failed: {err}"))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .map_err(|err| format!("semantic cache pragma failed: {err}"))?;
    initialize_schema(&conn).map_err(|err| format!("semantic cache schema failed: {err}"))?;
    Ok(conn)
}

fn initialize_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        &format!(
            "CREATE TABLE IF NOT EXISTS {CACHE_TABLE} (
                cache_id TEXT PRIMARY KEY,
                prompt_hash TEXT NOT NULL,
                model TEXT NOT NULL,
                prompt_text TEXT NOT NULL,
                embedding TEXT NOT NULL,
                embedding_blob BLOB,
                embedding_dimensions INTEGER NOT NULL DEFAULT 0,
                embedding_format TEXT NOT NULL DEFAULT '',
                response_json TEXT NOT NULL,
                usage_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                last_hit_at INTEGER NOT NULL,
                hit_count INTEGER NOT NULL,
                cache_version TEXT NOT NULL DEFAULT '',
                scope TEXT NOT NULL DEFAULT 'global',
                quality_score REAL NOT NULL DEFAULT 0,
                query_text TEXT NOT NULL DEFAULT ''
            )"
        ),
        [],
    )?;
    let mut existing = HashSet::new();
    {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({CACHE_TABLE})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let Ok(name) = row.get::<_, String>(1) {
                existing.insert(name);
            }
        }
    }
    for (name, definition) in MIGRATION_COLUMNS {
        if !existing.contains(name) {
            conn.execute(
                &format!("ALTER TABLE {CACHE_TABLE} ADD COLUMN {name} {definition}"),
                [],
            )?;
        }
    }
    conn.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS idx_{CACHE_TABLE}_model ON {CACHE_TABLE}(model, updated_at)"
        ),
        [],
    )?;
    conn.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS idx_{CACHE_TABLE}_ns ON {CACHE_TABLE}(model, cache_version, scope, updated_at)"
        ),
        [],
    )?;
    conn.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS idx_{CACHE_TABLE}_hash ON {CACHE_TABLE}(prompt_hash, model)"
        ),
        [],
    )?;
    Ok(())
}

fn decode_f64le_blob(blob: &[u8], declared_dims: i64, expected_dims: usize) -> Option<Vec<f64>> {
    if declared_dims <= 0
        || (declared_dims as usize) != expected_dims
        || blob.len() != expected_dims.saturating_mul(8)
    {
        return None;
    }
    let mut decoded = Vec::with_capacity(expected_dims);
    for chunk in blob.chunks_exact(8) {
        let bytes: [u8; 8] = chunk.try_into().ok()?;
        let val = f64::from_le_bytes(bytes);
        if !val.is_finite() {
            return None;
        }
        decoded.push(val);
    }
    Some(decoded)
}

fn decode_candidate_vector(
    row: &CandidateRow,
    expected_dims: usize,
) -> (Option<Vec<f64>>, bool, bool) {
    let has_blob_meta = !row.embedding_format.is_empty()
        || row.embedding_blob.is_some()
        || row.embedding_dimensions != 0;
    let mut invalid_blob = false;
    if row.embedding_format == EMBEDDING_FORMAT_F64LE_V1 {
        if let Some(decoded) = row
            .embedding_blob
            .as_deref()
            .and_then(|blob| decode_f64le_blob(blob, row.embedding_dimensions, expected_dims))
        {
            return (Some(decoded), true, false);
        }
        invalid_blob = true;
    } else if has_blob_meta {
        invalid_blob = true;
    }

    if let Some(parsed) = serde_json::from_str::<Vec<f64>>(&row.embedding_json)
        .ok()
        .filter(|vals| vals.len() == expected_dims && vals.iter().all(|v| v.is_finite()))
    {
        return (Some(parsed), false, invalid_blob);
    }
    (None, false, invalid_blob)
}

fn encode_embedding_representations(
    raw: &[f64],
    expected_dims: usize,
) -> Result<(Vec<f64>, String, Vec<u8>), String> {
    if expected_dims == 0 || expected_dims > MAX_EMBEDDING_DIMENSIONS || raw.len() != expected_dims
    {
        return Err("embedding_dimension_mismatch".to_string());
    }
    let rounded: Vec<f64> = raw.iter().map(|v| round_six(*v)).collect();
    if !rounded.iter().all(|v| v.is_finite()) {
        return Err("non_finite_embedding".to_string());
    }
    let json_text =
        serde_json::to_string(&rounded).map_err(|err| format!("json_encode_failed: {err}"))?;
    let mut blob = Vec::with_capacity(expected_dims * 8);
    for value in &rounded {
        blob.extend_from_slice(&value.to_le_bytes());
    }
    Ok((rounded, json_text, blob))
}

fn fetch_candidates(
    conn: &Connection,
    model: &str,
    version: &str,
    scope: &str,
    limit: i64,
) -> Result<Vec<CandidateRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!(
        "SELECT
            cache_id, prompt_hash, embedding, embedding_blob,
            embedding_dimensions, embedding_format,
            response_json, usage_json, updated_at, hit_count, quality_score
         FROM {CACHE_TABLE}
         WHERE model = ?1 AND cache_version = ?2 AND scope = ?3
         ORDER BY updated_at DESC
         LIMIT ?4"
    ))?;
    let rows = stmt.query_map(params![model, version, scope, limit], |row| {
        Ok(CandidateRow {
            cache_id: row.get(0)?,
            prompt_hash: row.get(1)?,
            embedding_json: row.get(2)?,
            embedding_blob: row.get(3)?,
            embedding_dimensions: row.get(4)?,
            embedding_format: row.get(5)?,
            response_json: row.get(6)?,
            usage_json: row.get(7)?,
            updated_at: row.get(8)?,
            hit_count: row.get(9)?,
            quality_score: row.get(10)?,
        })
    })?;
    let mut result = Vec::new();
    for item in rows {
        result.push(item?);
    }
    Ok(result)
}

pub(crate) fn lookup(root: &Path, payload: &Value, body: &Value) -> Option<CacheLookupOutcome> {
    if !crate::may_write_native_store("semantic_cache_store") {
        return None;
    }
    let settings = SemanticCacheSettings::from_env();
    let mut diagnostics = base_diagnostics(&settings);
    let reason = skip_reason(&settings, payload, body);
    if !reason.is_empty() {
        diagnostics["skippedReason"] = json!(reason);
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    }

    let prompt_text = prompt_text_for_body(body);
    let prompt_chars = prompt_text.chars().count();
    if prompt_text.is_empty() {
        diagnostics["skippedReason"] = json!("empty_prompt");
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    }
    if prompt_chars > settings.max_prompt_chars {
        diagnostics["promptChars"] = json!(prompt_chars);
        diagnostics["skippedReason"] = json!("prompt_too_large");
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    }

    let model = body
        .get("model")
        .filter(|v| python_truthy(v))
        .map(value_str)
        .unwrap_or_default();
    let scope = scope_for(payload);
    let exact_only = count_payload_attachments(payload.get("messages")) > 0;
    let now = unix_now_secs();

    diagnostics["checked"] = json!(true);
    diagnostics["promptChars"] = json!(prompt_chars);
    diagnostics["cacheVersion"] = json!(settings.cache_version);
    diagnostics["scope"] = json!(scope);
    diagnostics["exactMatchOnly"] = json!(exact_only);
    let (embedding_text, cache_scope) = match embedding_input(&settings, body, &prompt_text, &scope)
    {
        Ok(input) => input,
        Err(reason) => {
            diagnostics["skippedReason"] = json!(reason);
            return Some(CacheLookupOutcome {
                diagnostics,
                hit: None,
            });
        }
    };

    let prompt_hash = blake2b_hex(embedding_text.as_bytes(), 16);
    let conn = match open_rw_db(root) {
        Ok(conn) => conn,
        Err(err) => {
            diagnostics["skippedReason"] = json!("lookup_error");
            diagnostics["lastError"] = json!(err);
            return Some(CacheLookupOutcome {
                diagnostics,
                hit: None,
            });
        }
    };

    let rows = match fetch_candidates(
        &conn,
        &model,
        &settings.cache_version,
        &cache_scope,
        settings.max_items,
    ) {
        Ok(rows) => rows,
        Err(err) => {
            diagnostics["skippedReason"] = json!("lookup_error");
            diagnostics["lastError"] = json!(format!("semantic cache lookup failed: {err}"));
            return Some(CacheLookupOutcome {
                diagnostics,
                hit: None,
            });
        }
    };

    let eligible: Vec<&CandidateRow> = rows
        .iter()
        .filter(|row| not_expired(row.updated_at, settings.ttl_seconds, now))
        .collect();

    let mut chosen: Option<(&CandidateRow, f64, &'static str)> = None;
    for row in &eligible {
        if row.prompt_hash == prompt_hash {
            chosen = Some((*row, 1.0, "exact"));
            break;
        }
    }

    if chosen.is_none() && !exact_only && !eligible.is_empty() {
        let dims = (settings.dimensions.max(1) as usize).min(MAX_EMBEDDING_DIMENSIONS);
        let query_vec = match cache_vector(&settings, embedding_text, dims) {
            Ok(vector) => vector,
            Err(error) => {
                diagnostics["skippedReason"] = json!("embedding_unavailable");
                diagnostics["lastError"] = json!(error);
                return Some(CacheLookupOutcome {
                    diagnostics,
                    hit: None,
                });
            }
        };
        let mut blob_candidates: usize = 0;
        let mut legacy_candidates: usize = 0;
        let mut invalid_blob_candidates: usize = 0;
        let mut best_row: Option<&CandidateRow> = None;
        let mut best_similarity = 0.0_f64;

        for row in eligible {
            let (maybe_vec, used_blob, invalid_blob) = decode_candidate_vector(row, dims);
            if invalid_blob {
                invalid_blob_candidates += 1;
            }
            if let Some(candidate_vec) = maybe_vec {
                if used_blob {
                    blob_candidates += 1;
                } else {
                    legacy_candidates += 1;
                }
                let score = similarity(&query_vec, &candidate_vec);
                if score > best_similarity {
                    best_similarity = score;
                    best_row = Some(row);
                }
            }
        }
        let embedding_storage = if blob_candidates > 0 && legacy_candidates > 0 {
            "mixed"
        } else if blob_candidates > 0 {
            "blob"
        } else {
            "json"
        };
        diagnostics["embeddingStorage"] = json!(embedding_storage);
        diagnostics["blobCandidates"] = json!(blob_candidates);
        diagnostics["legacyCandidates"] = json!(legacy_candidates);
        diagnostics["invalidBlobCandidates"] = json!(invalid_blob_candidates);
        if let Some(row) = best_row {
            chosen = Some((row, best_similarity, "rust"));
        }
    }

    let (best_row, best_similarity, ranking_backend) = match chosen {
        Some(found) => found,
        None => {
            diagnostics["similarity"] = json!(0.0);
            diagnostics["rankingBackend"] = json!("rust");
            return Some(CacheLookupOutcome {
                diagnostics,
                hit: None,
            });
        }
    };

    diagnostics["similarity"] = json!(round_similarity(best_similarity));
    diagnostics["rankingBackend"] = json!(ranking_backend);
    if best_similarity < settings.threshold {
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    }

    let Ok(response_value) = serde_json::from_str::<Value>(&best_row.response_json) else {
        diagnostics["skippedReason"] = json!("bad_cache_record");
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    };
    let Some(response_obj) = response_value.as_object() else {
        diagnostics["skippedReason"] = json!("bad_cache_record");
        return Some(CacheLookupOutcome {
            diagnostics,
            hit: None,
        });
    };

    let _ = conn.execute(
        &format!(
            "UPDATE {CACHE_TABLE} SET hit_count = hit_count + 1, last_hit_at = ?1, updated_at = ?1 WHERE cache_id = ?2"
        ),
        params![now, best_row.cache_id],
    );
    let saved_usage = serde_json::from_str::<Value>(&best_row.usage_json)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));

    diagnostics["hit"] = json!(true);
    diagnostics["cacheId"] = json!(best_row.cache_id);
    diagnostics["promptHash"] = json!(prompt_hash);
    diagnostics["qualityScore"] = json!(best_row.quality_score);
    diagnostics["hitCount"] = json!(best_row.hit_count + 1);
    diagnostics["savedUsage"] = saved_usage.clone();

    let hit = CacheHit {
        id: format!(
            "semantic-cache-{}",
            best_row.cache_id.chars().take(12).collect::<String>()
        ),
        model: response_obj
            .get("model")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_else(|| model.clone()),
        content: response_obj
            .get("content")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_default(),
        reasoning: response_obj
            .get("reasoning")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_default(),
        usage: json!({}),
    };

    Some(CacheLookupOutcome {
        diagnostics,
        hit: Some(hit),
    })
}

pub(crate) async fn lookup_turn(
    root: &Path,
    payload: &Value,
    body: &Value,
) -> Option<CacheLookupOutcome> {
    if !crate::may_write_native_store("semantic_cache_store") {
        return None;
    }
    let root = root.to_path_buf();
    let payload = payload.clone();
    let body = body.clone();
    tokio::task::spawn_blocking(move || lookup(&root, &payload, &body))
        .await
        .ok()
        .flatten()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn store(
    root: &Path,
    payload: &Value,
    body: &Value,
    model: &str,
    content: &str,
    reasoning: &str,
    usage: &Value,
    has_side_effects: bool,
) -> Option<Value> {
    if !crate::may_write_native_store("semantic_cache_store") {
        return None;
    }
    let settings = SemanticCacheSettings::from_env();
    let mut diagnostics = json!({"stored": false});
    let reason = skip_reason(&settings, payload, body);
    if !reason.is_empty() {
        diagnostics["storeSkippedReason"] = json!(reason);
        return Some(diagnostics);
    }

    let prompt_text = prompt_text_for_body(body);
    if prompt_text.is_empty() || content.is_empty() {
        diagnostics["storeSkippedReason"] = json!("empty_prompt_or_response");
        return Some(diagnostics);
    }
    if prompt_text.chars().count() > settings.max_prompt_chars {
        diagnostics["storeSkippedReason"] = json!("prompt_too_large");
        return Some(diagnostics);
    }
    if content.chars().count() > settings.max_response_chars {
        diagnostics["storeSkippedReason"] = json!("response_too_large");
        return Some(diagnostics);
    }
    if has_side_effects {
        diagnostics["storeSkippedReason"] = json!("side_effect_response");
        return Some(diagnostics);
    }

    let score = quality_score(content);
    diagnostics["qualityScore"] = json!(score);
    if settings.min_quality > 0.0 && score < settings.min_quality {
        diagnostics["storeSkippedReason"] = json!("low_quality");
        return Some(diagnostics);
    }

    let effective_model = if model.is_empty() {
        body.get("model")
            .filter(|v| python_truthy(v))
            .map(value_str)
            .unwrap_or_default()
    } else {
        model.to_string()
    };
    let body_model = body
        .get("model")
        .filter(|v| python_truthy(v))
        .map(value_str)
        .unwrap_or_default();
    let response_doc = json!({
        "model": effective_model,
        "content": content,
        "reasoning": reasoning,
    });
    let usage_doc = if usage.is_object() {
        usage.clone()
    } else {
        json!({})
    };
    let scope = scope_for(payload);
    let query_text = query_text_for(payload);
    let now = unix_now_secs();
    let dims = (settings.dimensions.max(1) as usize).min(MAX_EMBEDDING_DIMENSIONS);
    let (embedding_text, cache_scope) = match embedding_input(&settings, body, &prompt_text, &scope)
    {
        Ok(input) => input,
        Err(reason) => {
            diagnostics["storeSkippedReason"] = json!(reason);
            return Some(diagnostics);
        }
    };
    let prompt_hash = blake2b_hex(embedding_text.as_bytes(), 16);
    let embedding = match cache_vector(&settings, embedding_text, dims) {
        Ok(vector) => vector,
        Err(error) => {
            diagnostics["storeSkippedReason"] = json!("embedding_unavailable");
            diagnostics["lastError"] = json!(error);
            return Some(diagnostics);
        }
    };
    let (rounded, json_text, blob) = match encode_embedding_representations(&embedding, dims) {
        Ok(encoded) => encoded,
        Err(err) => {
            diagnostics["storeSkippedReason"] = json!("store_error");
            diagnostics["lastError"] = json!(format!("semantic cache store failed: {err}"));
            return Some(diagnostics);
        }
    };

    let conn = match open_rw_db(root) {
        Ok(conn) => conn,
        Err(err) => {
            diagnostics["storeSkippedReason"] = json!("store_error");
            diagnostics["lastError"] = json!(err);
            return Some(diagnostics);
        }
    };

    let existing_id: Option<String> = conn
        .query_row(
            &format!(
                "SELECT cache_id FROM {CACHE_TABLE}
                 WHERE prompt_hash = ?1 AND model = ?2 AND cache_version = ?3 AND scope = ?4
                 ORDER BY updated_at DESC LIMIT 1"
            ),
            params![prompt_hash, body_model, settings.cache_version, cache_scope],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let cache_id = match existing_id {
        Some(id) if !id.is_empty() => id,
        _ => match SystemEntropy.new_file_id() {
            Ok(id) => id,
            Err(err) => {
                diagnostics["storeSkippedReason"] = json!("store_error");
                diagnostics["lastError"] = json!(err.message);
                return Some(diagnostics);
            }
        },
    };

    let resp_str = serde_json::to_string(&response_doc).unwrap_or_else(|_| "{}".to_string());
    let usage_str = serde_json::to_string(&usage_doc).unwrap_or_else(|_| "{}".to_string());

    let insert_res = conn.execute(
        &format!(
            "INSERT INTO {CACHE_TABLE} (
                cache_id, prompt_hash, model, prompt_text,
                embedding, embedding_blob, embedding_dimensions, embedding_format,
                response_json, usage_json,
                created_at, updated_at, last_hit_at, hit_count,
                cache_version, scope, quality_score, query_text
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13, ?14, ?15, ?16)
             ON CONFLICT(cache_id) DO UPDATE SET
                prompt_text = excluded.prompt_text,
                embedding = excluded.embedding,
                embedding_blob = excluded.embedding_blob,
                embedding_dimensions = excluded.embedding_dimensions,
                embedding_format = excluded.embedding_format,
                response_json = excluded.response_json,
                usage_json = excluded.usage_json,
                updated_at = excluded.updated_at,
                quality_score = excluded.quality_score,
                query_text = excluded.query_text"
        ),
        params![
            cache_id,
            prompt_hash,
            body_model,
            prompt_text,
            json_text,
            blob,
            rounded.len() as i64,
            EMBEDDING_FORMAT_F64LE_V1,
            resp_str,
            usage_str,
            now,
            now,
            settings.cache_version,
            cache_scope,
            score,
            query_text,
        ],
    );
    if let Err(err) = insert_res {
        diagnostics["storeSkippedReason"] = json!("store_error");
        diagnostics["lastError"] = json!(format!("semantic cache store failed: {err}"));
        return Some(diagnostics);
    }

    let _ = conn.execute(
        &format!(
            "DELETE FROM {CACHE_TABLE}
             WHERE cache_id IN (
                 SELECT cache_id FROM {CACHE_TABLE}
                 ORDER BY updated_at DESC
                 LIMIT -1 OFFSET ?1
             )"
        ),
        params![settings.max_items],
    );

    diagnostics["stored"] = json!(true);
    diagnostics["cacheId"] = json!(cache_id);
    diagnostics["promptHash"] = json!(prompt_hash);
    diagnostics["scope"] = json!(scope);
    diagnostics["cacheVersion"] = json!(settings.cache_version);
    diagnostics["embeddingStorage"] = json!("blob");
    diagnostics["embeddingDimensions"] = json!(rounded.len());
    diagnostics["embeddingFormat"] = json!(EMBEDDING_FORMAT_F64LE_V1);
    Some(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::bucket_ambient_clock;

    #[test]
    fn semantic_scope_uses_the_hour_and_keeps_dynamic_instructions() {
        let frame = |local, utc, context| {
            format!(
                "[Per-turn context]\n\n[Current time]\nLocal time: {local} (CST)\nUTC time: {utc}\nInstruction.\n\n{context}"
            )
        };
        let first = frame(
            "2026-12-12T09:00:01+08:00",
            "2026-12-12T01:00:01Z",
            "Summary A",
        );
        let later = frame(
            "2026-12-12T09:59:59+08:00",
            "2026-12-12T01:59:59Z",
            "Summary A",
        );
        let next_hour = frame(
            "2026-12-12T10:00:00+08:00",
            "2026-12-12T02:00:00Z",
            "Summary A",
        );
        let changed = frame(
            "2026-12-12T09:00:01+08:00",
            "2026-12-12T01:00:01Z",
            "Summary B",
        );
        let first = bucket_ambient_clock(&first).unwrap();
        assert_eq!(Some(&first), bucket_ambient_clock(&later).as_ref());
        assert_ne!(Some(&first), bucket_ambient_clock(&next_hour).as_ref());
        assert_ne!(Some(&first), bucket_ambient_clock(&changed).as_ref());
        assert!(first.ends_with("\n\nSummary A"));
    }
}

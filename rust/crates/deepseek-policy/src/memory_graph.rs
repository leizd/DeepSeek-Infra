//! Memory 2.0: Structured Knowledge Graph, Exponential Temporal Decay,
//! Multi-Class Conflict Detection, and Explainable Provenance Traceback.
//!
//! Built as a backward-compatible deterministic layer over `.memory/memories.json`
//! (owned by [`crate::memory`]). Persisted graph metadata (superseding edges,
//! dismissed conflicts, and access reinforcement counters) lives in
//! `.memory/graph.json` under the same `memory_store` write gate and workspace
//! mutation fence. Read operations never create `.memory/` or mutate disk state.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::app_error::AppError;
use crate::core_utils::{Clock, encode_lower_hex};
use crate::file_lock::FileLockGuard;
use crate::memory::{memory_conflict_key, memory_dir, memory_lock_path};
use crate::memory_schema as memory_v3;
use crate::workspace_schema::{read_json_file, write_json_atomic};

pub const MEMORY_GRAPH_SCHEMA_VERSION: &str = "memory-graph-v2";

/// Category/type half-life table (in days).
pub fn half_life_days_for_category(category: &str) -> f64 {
    match category.trim().to_ascii_lowercase().as_str() {
        "todo" => 14.0,
        "summary" => 45.0,
        "project" => 60.0,
        "fact" => 90.0,
        "artifact_ref" => 120.0,
        "preference" => 180.0,
        "instruction" => 365.0,
        _ => 90.0,
    }
}

pub fn memory_graph_file(root: &Path) -> PathBuf {
    memory_dir(root).join("graph.json")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDecayInfo {
    pub base_confidence: f64,
    pub half_life_days: f64,
    pub age_days: f64,
    pub decay_factor: f64,
    pub reinforcement_boost: f64,
    pub effective_strength: f64,
    pub tier: String,
    pub expired: bool,
    pub pinned: bool,
    pub reference_timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntityNode {
    pub id: String,
    pub label: String,
    pub entity_type: String,
    pub scope: String,
    pub mention_count: usize,
    pub memory_ids: Vec<String>,
    pub effective_strength: f64,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub has_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryFactTriple {
    pub id: String,
    pub memory_id: String,
    pub scope: String,
    pub subject_id: String,
    pub subject_label: String,
    pub predicate: String,
    pub object_id: String,
    pub object_label: String,
    pub polarity: String,
    pub confidence: f64,
    pub effective_strength: f64,
    pub extracted_by: String,
    pub evidence_snippet: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGraphEdge {
    pub id: String,
    pub source: String,
    pub target: String,
    pub relation: String,
    pub kind: String,
    pub weight: f64,
    pub memory_ids: Vec<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGraphConflict {
    pub conflict_id: String,
    pub kind: String,
    pub scope: String,
    pub subject: String,
    pub predicate: String,
    pub memory_ids: Vec<String>,
    pub values: Vec<String>,
    pub severity: String,
    pub explanation: String,
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupersedeRecord {
    pub from_memory_id: String,
    pub to_memory_id: String,
    pub conflict_id: String,
    pub reason: String,
    pub resolved_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedGraphState {
    #[serde(default)]
    supersedes: Vec<SupersedeRecord>,
    #[serde(default)]
    dismissed_conflict_ids: Vec<String>,
    #[serde(default)]
    access_counts: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGraphSummary {
    pub total_memories: usize,
    pub active_memories: usize,
    pub fading_memories: usize,
    pub stale_or_expired_memories: usize,
    pub pinned_memories: usize,
    pub entity_count: usize,
    pub triple_count: usize,
    pub edge_count: usize,
    pub open_conflict_count: usize,
    pub average_strength: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryWithDecay {
    pub id: String,
    pub content: String,
    pub category: String,
    pub r#type: String,
    pub scope: String,
    pub pinned: bool,
    pub confidence: f64,
    pub source: Value,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub decay: MemoryDecayInfo,
    pub entity_ids: Vec<String>,
    pub triple_ids: Vec<String>,
    pub conflict_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGraphSnapshot {
    pub ok: bool,
    pub schema_version: String,
    pub generated_at: String,
    pub summary: MemoryGraphSummary,
    pub nodes: Vec<MemoryEntityNode>,
    pub edges: Vec<MemoryGraphEdge>,
    pub triples: Vec<MemoryFactTriple>,
    pub conflicts: Vec<MemoryGraphConflict>,
    pub memories: Vec<MemoryWithDecay>,
    pub supersedes: Vec<SupersedeRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryTraceback {
    pub ok: bool,
    pub memory_id: String,
    pub memory: MemoryWithDecay,
    pub decay: MemoryDecayInfo,
    pub entities: Vec<MemoryEntityNode>,
    pub triples: Vec<MemoryFactTriple>,
    pub conflicts: Vec<MemoryGraphConflict>,
    pub supersedes: Vec<SupersedeRecord>,
    pub superseded_by: Vec<SupersedeRecord>,
    pub linked_memories: Vec<LinkedMemorySummary>,
    pub source_provenance: Value,
    pub explanation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedMemorySummary {
    pub id: String,
    pub content: String,
    pub scope: String,
    pub effective_strength: f64,
    pub shared_entities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictResolutionRequest {
    pub conflict_id: String,
    pub strategy: String,
    #[serde(default)]
    pub keep_memory_id: String,
    #[serde(default)]
    pub replace_ids: Vec<String>,
    #[serde(default)]
    pub merged_content: String,
}

fn short_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    let hex = encode_lower_hex(&hasher.finalize());
    hex[..16].to_string()
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn now_utc(clock: &dyn Clock) -> (String, DateTime<Utc>) {
    let iso = clock.now_iso();
    let dt = parse_timestamp(&iso).unwrap_or_else(Utc::now);
    (iso, dt)
}

/// Computes deterministic exponential temporal decay for a single memory entry.
pub fn compute_decay(
    memory: &Value,
    now: DateTime<Utc>,
    access_count: u32,
    half_life_scale: f64,
) -> MemoryDecayInfo {
    let category = memory
        .get("type")
        .or_else(|| memory.get("category"))
        .and_then(Value::as_str)
        .unwrap_or("fact");
    let scale = if half_life_scale.is_finite() && half_life_scale > 0.05 {
        half_life_scale.clamp(0.1, 10.0)
    } else {
        1.0
    };
    let half_life_days = round4(half_life_days_for_category(category) * scale);
    let base_confidence = round4(memory_v3::public_confidence(memory.get("confidence")));
    let pinned = memory
        .get("pinned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reference_timestamp = memory
        .get("updatedAt")
        .or_else(|| memory.get("createdAt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = memory
        .get("expiresAt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let age_days = parse_timestamp(&reference_timestamp)
        .map(|ts| {
            let secs = (now - ts).num_seconds().max(0) as f64;
            round4(secs / 86_400.0)
        })
        .unwrap_or(0.0);

    let expired = expires_at
        .as_deref()
        .and_then(parse_timestamp)
        .is_some_and(|exp| exp <= now);

    let reinforcement_boost = round4((f64::from(access_count) * 0.03).min(0.15));

    if expired {
        return MemoryDecayInfo {
            base_confidence,
            half_life_days,
            age_days,
            decay_factor: 0.0,
            reinforcement_boost: 0.0,
            effective_strength: 0.0,
            tier: "expired".to_string(),
            expired: true,
            pinned,
            reference_timestamp,
            expires_at,
        };
    }

    if pinned {
        return MemoryDecayInfo {
            base_confidence,
            half_life_days,
            age_days,
            decay_factor: 1.0,
            reinforcement_boost,
            effective_strength: round4(base_confidence.max(0.95)),
            tier: "pinned".to_string(),
            expired: false,
            pinned: true,
            reference_timestamp,
            expires_at,
        };
    }

    let decay_factor = round4(0.5_f64.powf(age_days / half_life_days));
    let effective_strength =
        round4((base_confidence * decay_factor + reinforcement_boost).clamp(0.0, 1.0));
    let tier = if effective_strength >= 0.75 {
        "fresh"
    } else if effective_strength >= 0.45 {
        "active"
    } else if effective_strength >= 0.20 {
        "fading"
    } else {
        "stale"
    }
    .to_string();

    MemoryDecayInfo {
        base_confidence,
        half_life_days,
        age_days,
        decay_factor,
        reinforcement_boost,
        effective_strength,
        tier,
        expired: false,
        pinned: false,
        reference_timestamp,
        expires_at,
    }
}

struct ExtractedEntity {
    key: String,
    label: String,
    entity_type: &'static str,
}

struct ExtractedTriple {
    subject: ExtractedEntity,
    predicate: String,
    object: ExtractedEntity,
    polarity: &'static str,
}

const KNOWN_TECH_ENTITIES: [(&str, &str, &str); 34] = [
    ("rust", "Rust", "technology"),
    ("golang", "Go", "technology"),
    ("python", "Python", "technology"),
    ("typescript", "TypeScript", "technology"),
    ("javascript", "JavaScript", "technology"),
    ("react", "React", "technology"),
    ("vue", "Vue", "technology"),
    ("angular", "Angular", "technology"),
    ("svelte", "Svelte", "technology"),
    ("next.js", "Next.js", "technology"),
    ("vite", "Vite", "tool"),
    ("sqlite", "SQLite", "technology"),
    ("postgresql", "PostgreSQL", "technology"),
    ("postgres", "PostgreSQL", "technology"),
    ("mysql", "MySQL", "technology"),
    ("redis", "Redis", "technology"),
    ("minio", "MinIO", "tool"),
    ("docker", "Docker", "tool"),
    ("kubernetes", "Kubernetes", "tool"),
    ("linux", "Linux", "technology"),
    ("windows", "Windows", "technology"),
    ("macos", "macOS", "technology"),
    ("android", "Android", "technology"),
    ("axum", "Axum", "technology"),
    ("tokio", "Tokio", "technology"),
    ("grpc", "gRPC", "technology"),
    ("protobuf", "Protobuf", "technology"),
    ("mcp", "MCP", "technology"),
    ("a2a", "A2A", "technology"),
    ("playwright", "Playwright", "tool"),
    ("homebrew", "Homebrew", "tool"),
    ("winget", "Winget", "tool"),
    ("scoop", "Scoop", "tool"),
    ("deepseek", "DeepSeek", "project"),
];

const FRONTEND_FRAMEWORKS: [&str; 5] = ["react", "vue", "angular", "svelte", "next.js"];
const DATABASES: [&str; 4] = ["sqlite", "postgresql", "mysql", "redis"];

fn canonical_entity_key(entity_type: &str, label: &str) -> String {
    let normalized = label
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric()
                || ('\u{4e00}'..='\u{9fff}').contains(&c)
                || matches!(c, '_' | '-' | '.')
            {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let compact = normalized.trim_matches('_').to_string();
    format!(
        "ent:{entity_type}:{}",
        if compact.is_empty() {
            "unknown"
        } else {
            &compact
        }
    )
}

fn default_subject_for_scope(scope: &str) -> ExtractedEntity {
    if let Some(project) = scope.strip_prefix("project:") {
        return ExtractedEntity {
            key: canonical_entity_key("project", project),
            label: format!("project:{project}"),
            entity_type: "project",
        };
    }
    if let Some(skill) = scope.strip_prefix("skill:") {
        return ExtractedEntity {
            key: canonical_entity_key("tool", skill),
            label: format!("skill:{skill}"),
            entity_type: "tool",
        };
    }
    if let Some(automation) = scope.strip_prefix("automation:") {
        return ExtractedEntity {
            key: canonical_entity_key("tool", automation),
            label: format!("automation:{automation}"),
            entity_type: "tool",
        };
    }
    ExtractedEntity {
        key: "ent:person:user".to_string(),
        label: "User".to_string(),
        entity_type: "person",
    }
}

fn regex_backtick() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([A-Za-z0-9_./:-]{2,48})`").expect("backtick regex"))
}

fn regex_negative_cue() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:avoid|don't\s+use|do\s+not\s+use|never\s+use|stop\s+using|dislike|hate|ban|forbid)\b|不要用|不用|避免使用|避免|禁止使用|禁止|弃用|讨厌)")
            .expect("negative cue regex")
    })
}

fn regex_positive_cue() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:prefer|prefers|use|uses|using|choose|adopt|like|likes|love|switch\s+to|migrated\s+to)\b|偏好|喜欢|倾向|使用|采用|改用|切换为|切换到|优先)")
            .expect("positive cue regex")
    })
}

fn regex_name_zh_en() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:call\s+me\s+|my\s+name\s+is\s+|叫我|称呼我为?|名字是)([A-Za-z0-9_\-\u{4e00}-\u{9fff}]{1,28})")
            .expect("name regex")
    })
}

fn regex_timezone() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:timezone|time\s+zone|时区)(?:\s*[:：=is为是]\s*)([A-Za-z0-9_/+:-]{2,32})",
        )
        .expect("timezone regex")
    })
}

fn regex_project_mention() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:project|repo|仓库|项目)[：:\s-]+([A-Za-z0-9_.\-\u{4e00}-\u{9fff}]{2,40})",
        )
        .expect("project mention regex")
    })
}

fn regex_word_token(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
}

fn contains_tech_term(lowered: &str, needle: &str) -> bool {
    if !regex_word_token(needle) {
        return lowered.contains(needle);
    }
    let bytes = lowered.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.len() > bytes.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = lowered[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let end = abs + nbytes.len();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn extract_entities_and_triples(
    content: &str,
    category: &str,
    scope: &str,
) -> (Vec<ExtractedEntity>, Vec<ExtractedTriple>) {
    let mut entities: Vec<ExtractedEntity> = Vec::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut triples: Vec<ExtractedTriple> = Vec::new();

    let push_entity =
        |list: &mut Vec<ExtractedEntity>, seen: &mut BTreeSet<String>, entity: ExtractedEntity| {
            if seen.insert(entity.key.clone()) {
                list.push(entity);
            }
        };

    let subject = default_subject_for_scope(scope);
    push_entity(
        &mut entities,
        &mut seen_keys,
        ExtractedEntity {
            key: subject.key.clone(),
            label: subject.label.clone(),
            entity_type: subject.entity_type,
        },
    );

    let lowered = content.to_lowercase();
    let is_negative = regex_negative_cue().is_match(content);
    let is_positive = regex_positive_cue().is_match(content);
    let polarity = if is_negative { "negative" } else { "positive" };

    // 1. Named user addressing
    if let Some(caps) = regex_name_zh_en().captures(content) {
        if let Some(m) = caps.get(1) {
            let name = m.as_str().trim().to_string();
            if !name.is_empty() {
                let obj = ExtractedEntity {
                    key: canonical_entity_key("person", &name),
                    label: name,
                    entity_type: "person",
                };
                push_entity(
                    &mut entities,
                    &mut seen_keys,
                    ExtractedEntity {
                        key: obj.key.clone(),
                        label: obj.label.clone(),
                        entity_type: obj.entity_type,
                    },
                );
                triples.push(ExtractedTriple {
                    subject: ExtractedEntity {
                        key: subject.key.clone(),
                        label: subject.label.clone(),
                        entity_type: subject.entity_type,
                    },
                    predicate: "named".to_string(),
                    object: obj,
                    polarity: "positive",
                });
            }
        }
    }

    // 2. Timezone
    if let Some(caps) = regex_timezone().captures(content) {
        if let Some(m) = caps.get(1) {
            let tz = m.as_str().trim().to_string();
            if !tz.is_empty() {
                let obj = ExtractedEntity {
                    key: canonical_entity_key("location", &tz),
                    label: tz,
                    entity_type: "location",
                };
                push_entity(
                    &mut entities,
                    &mut seen_keys,
                    ExtractedEntity {
                        key: obj.key.clone(),
                        label: obj.label.clone(),
                        entity_type: obj.entity_type,
                    },
                );
                triples.push(ExtractedTriple {
                    subject: ExtractedEntity {
                        key: subject.key.clone(),
                        label: subject.label.clone(),
                        entity_type: subject.entity_type,
                    },
                    predicate: "timezone".to_string(),
                    object: obj,
                    polarity: "positive",
                });
            }
        }
    }

    // 3. Language preference
    let mentions_zh = lowered.contains("中文") || lowered.contains("chinese");
    let mentions_en =
        lowered.contains("英文") || lowered.contains("英语") || lowered.contains("english");
    if mentions_zh ^ mentions_en {
        let lang_label = if mentions_zh { "Chinese" } else { "English" };
        let obj = ExtractedEntity {
            key: canonical_entity_key("preference", lang_label),
            label: lang_label.to_string(),
            entity_type: "preference",
        };
        push_entity(
            &mut entities,
            &mut seen_keys,
            ExtractedEntity {
                key: obj.key.clone(),
                label: obj.label.clone(),
                entity_type: obj.entity_type,
            },
        );
        triples.push(ExtractedTriple {
            subject: ExtractedEntity {
                key: subject.key.clone(),
                label: subject.label.clone(),
                entity_type: subject.entity_type,
            },
            predicate: "language".to_string(),
            object: obj,
            polarity,
        });
    }

    // 4. Theme preference
    let mentions_dark = lowered.contains("深色")
        || lowered.contains("暗色")
        || lowered.contains("dark mode")
        || lowered.contains("dark theme");
    let mentions_light = lowered.contains("浅色")
        || lowered.contains("亮色")
        || lowered.contains("light mode")
        || lowered.contains("light theme");
    if mentions_dark ^ mentions_light {
        let theme_label = if mentions_dark {
            "Dark Theme"
        } else {
            "Light Theme"
        };
        let obj = ExtractedEntity {
            key: canonical_entity_key("preference", theme_label),
            label: theme_label.to_string(),
            entity_type: "preference",
        };
        push_entity(
            &mut entities,
            &mut seen_keys,
            ExtractedEntity {
                key: obj.key.clone(),
                label: obj.label.clone(),
                entity_type: obj.entity_type,
            },
        );
        triples.push(ExtractedTriple {
            subject: ExtractedEntity {
                key: subject.key.clone(),
                label: subject.label.clone(),
                entity_type: subject.entity_type,
            },
            predicate: "theme".to_string(),
            object: obj,
            polarity,
        });
    }

    // 5. Answer style preference
    let mentions_concise = lowered.contains("简洁")
        || lowered.contains("短回答")
        || lowered.contains("concise")
        || lowered.contains("brief");
    let mentions_detailed = lowered.contains("详细")
        || lowered.contains("一步一步")
        || lowered.contains("detailed")
        || lowered.contains("step by step");
    if mentions_concise ^ mentions_detailed {
        let style_label = if mentions_concise {
            "Concise Style"
        } else {
            "Detailed Style"
        };
        let obj = ExtractedEntity {
            key: canonical_entity_key("preference", style_label),
            label: style_label.to_string(),
            entity_type: "preference",
        };
        push_entity(
            &mut entities,
            &mut seen_keys,
            ExtractedEntity {
                key: obj.key.clone(),
                label: obj.label.clone(),
                entity_type: obj.entity_type,
            },
        );
        triples.push(ExtractedTriple {
            subject: ExtractedEntity {
                key: subject.key.clone(),
                label: subject.label.clone(),
                entity_type: subject.entity_type,
            },
            predicate: "answer_style".to_string(),
            object: obj,
            polarity,
        });
    }

    // 6. Mentioned projects
    let mut active_subject = ExtractedEntity {
        key: subject.key.clone(),
        label: subject.label.clone(),
        entity_type: subject.entity_type,
    };
    if let Some(caps) = regex_project_mention().captures(content) {
        if let Some(m) = caps.get(1) {
            let proj = m.as_str().trim().to_string();
            if !proj.is_empty() {
                let proj_ent = ExtractedEntity {
                    key: canonical_entity_key("project", &proj),
                    label: proj,
                    entity_type: "project",
                };
                push_entity(
                    &mut entities,
                    &mut seen_keys,
                    ExtractedEntity {
                        key: proj_ent.key.clone(),
                        label: proj_ent.label.clone(),
                        entity_type: proj_ent.entity_type,
                    },
                );
                if scope == "global" {
                    active_subject = proj_ent;
                }
            }
        }
    }

    // 7. Known technology & tool dictionary
    let mut matched_tech: Vec<(&str, &str, &str)> = Vec::new();
    for &(needle, canonical, etype) in &KNOWN_TECH_ENTITIES {
        if contains_tech_term(&lowered, needle)
            && !matched_tech.iter().any(|(_, c, _)| *c == canonical)
        {
            matched_tech.push((needle, canonical, etype));
        }
    }
    // Special case: standalone word "go" when clearly in tech context
    if !matched_tech.iter().any(|(_, c, _)| *c == "Go")
        && contains_tech_term(&lowered, "go")
        && (lowered.contains("go ")
            || lowered.contains("go/")
            || lowered.contains("go控制")
            || lowered.contains("go语言"))
        && (lowered.contains("rust")
            || lowered.contains("语言")
            || lowered.contains("服务")
            || lowered.contains("控制面")
            || lowered.contains("sdk"))
    {
        matched_tech.push(("go", "Go", "technology"));
    }

    for &(needle, canonical, etype) in &matched_tech {
        let obj = ExtractedEntity {
            key: canonical_entity_key(etype, canonical),
            label: canonical.to_string(),
            entity_type: etype,
        };
        push_entity(
            &mut entities,
            &mut seen_keys,
            ExtractedEntity {
                key: obj.key.clone(),
                label: obj.label.clone(),
                entity_type: obj.entity_type,
            },
        );
        let lower_canon = canonical.to_lowercase();
        let predicate = if is_negative {
            "avoids".to_string()
        } else if FRONTEND_FRAMEWORKS.contains(&needle)
            || FRONTEND_FRAMEWORKS.contains(&lower_canon.as_str())
        {
            "prefers_framework".to_string()
        } else if DATABASES.contains(&needle) || DATABASES.contains(&lower_canon.as_str()) {
            "uses_database".to_string()
        } else if is_positive || category == "preference" {
            "prefers".to_string()
        } else {
            "uses".to_string()
        };
        triples.push(ExtractedTriple {
            subject: ExtractedEntity {
                key: active_subject.key.clone(),
                label: active_subject.label.clone(),
                entity_type: active_subject.entity_type,
            },
            predicate,
            object: obj,
            polarity,
        });
    }

    // 8. Backtick-quoted code / tool identifiers
    for caps in regex_backtick().captures_iter(content) {
        if let Some(m) = caps.get(1) {
            let ident = m.as_str().trim().to_string();
            let obj = ExtractedEntity {
                key: canonical_entity_key("tool", &ident),
                label: ident,
                entity_type: "tool",
            };
            if seen_keys.insert(obj.key.clone()) {
                entities.push(ExtractedEntity {
                    key: obj.key.clone(),
                    label: obj.label.clone(),
                    entity_type: obj.entity_type,
                });
                triples.push(ExtractedTriple {
                    subject: ExtractedEntity {
                        key: active_subject.key.clone(),
                        label: active_subject.label.clone(),
                        entity_type: active_subject.entity_type,
                    },
                    predicate: if is_negative {
                        "avoids".to_string()
                    } else {
                        "references".to_string()
                    },
                    object: obj,
                    polarity,
                });
            }
        }
    }

    // 9. Fallback concept node so every memory is represented in the knowledge graph
    if triples.is_empty() {
        let concept_label: String = content.trim().chars().take(36).collect();
        let etype = match category {
            "todo" => "task",
            "preference" => "preference",
            "project" => "project",
            _ => "concept",
        };
        let obj = ExtractedEntity {
            key: canonical_entity_key(etype, &concept_label),
            label: concept_label,
            entity_type: etype,
        };
        push_entity(
            &mut entities,
            &mut seen_keys,
            ExtractedEntity {
                key: obj.key.clone(),
                label: obj.label.clone(),
                entity_type: obj.entity_type,
            },
        );
        triples.push(ExtractedTriple {
            subject: active_subject,
            predicate: match category {
                "todo" => "tracks_task".to_string(),
                "preference" => "prefers".to_string(),
                "instruction" => "instructs".to_string(),
                _ => "records_fact".to_string(),
            },
            object: obj,
            polarity,
        });
    }

    (entities, triples)
}

fn is_functional_predicate(predicate: &str) -> bool {
    matches!(
        predicate,
        "prefers_framework"
            | "uses_database"
            | "language"
            | "theme"
            | "timezone"
            | "answer_style"
            | "named"
    )
}

fn load_persisted_state(root: &Path) -> PersistedGraphState {
    let path = memory_graph_file(root);
    if !path.is_file() {
        return PersistedGraphState::default();
    }
    let raw = read_json_file(&path, json!({}));
    let supersedes = raw
        .get("supersedes")
        .and_then(|v| serde_json::from_value::<Vec<SupersedeRecord>>(v.clone()).ok())
        .unwrap_or_default();
    let dismissed_conflict_ids = raw
        .get("dismissedConflictIds")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    let access_counts = raw
        .get("accessCounts")
        .and_then(|v| serde_json::from_value::<BTreeMap<String, u32>>(v.clone()).ok())
        .unwrap_or_default();
    PersistedGraphState {
        supersedes,
        dismissed_conflict_ids,
        access_counts,
    }
}

/// Projects the full Memory 2.0 Knowledge Graph read-only without mutating disk.
pub fn build_memory_graph(
    root: &Path,
    scope_filter: &str,
    include_decayed: bool,
    half_life_scale: f64,
    clock: &dyn Clock,
) -> MemoryGraphSnapshot {
    let persisted = load_persisted_state(root);
    build_memory_graph_with_state(
        root,
        scope_filter,
        include_decayed,
        half_life_scale,
        clock,
        persisted,
    )
}

fn build_memory_graph_with_state(
    root: &Path,
    scope_filter: &str,
    include_decayed: bool,
    half_life_scale: f64,
    clock: &dyn Clock,
    persisted: PersistedGraphState,
) -> MemoryGraphSnapshot {
    let (generated_at, now) = now_utc(clock);
    let dismissed: BTreeSet<String> = persisted.dismissed_conflict_ids.iter().cloned().collect();
    let superseded_ids: BTreeSet<String> = persisted
        .supersedes
        .iter()
        .map(|rec| rec.to_memory_id.clone())
        .collect();

    let raw_memories = memory_v3::list_memories("", "", root, clock);
    let scope_filter = scope_filter.trim();

    let mut memories_out: Vec<MemoryWithDecay> = Vec::new();
    let mut node_map: BTreeMap<String, MemoryEntityNode> = BTreeMap::new();
    let mut triples_out: Vec<MemoryFactTriple> = Vec::new();
    let mut edge_map: BTreeMap<String, MemoryGraphEdge> = BTreeMap::new();

    for raw in &raw_memories {
        let id = raw
            .get("id")
            .or_else(|| raw.get("memoryId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = raw
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() || content.is_empty() {
            continue;
        }
        let storage_scope = raw
            .get("legacyScope")
            .or_else(|| raw.get("scope"))
            .and_then(Value::as_str)
            .unwrap_or("global")
            .to_string();
        if !scope_filter.is_empty()
            && scope_filter != "all"
            && storage_scope != scope_filter
            && !storage_scope.starts_with(&format!("{scope_filter}:"))
        {
            continue;
        }

        let access_count = persisted.access_counts.get(&id).copied().unwrap_or(0);
        let decay = compute_decay(raw, now, access_count, half_life_scale);
        if !include_decayed && matches!(decay.tier.as_str(), "stale" | "expired") {
            continue;
        }

        let category = raw
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("fact")
            .to_string();
        let mem_type = raw
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(&category)
            .to_string();
        let created_at = raw
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or(&generated_at)
            .to_string();
        let updated_at = raw
            .get("updatedAt")
            .and_then(Value::as_str)
            .unwrap_or(&created_at)
            .to_string();
        let source = raw
            .get("source")
            .cloned()
            .unwrap_or_else(|| json!({"kind": "manual"}));

        let (extracted_entities, extracted_triples) =
            extract_entities_and_triples(&content, &mem_type, &storage_scope);

        let mut mem_entity_ids = Vec::new();
        for ent in extracted_entities {
            mem_entity_ids.push(ent.key.clone());
            node_map
                .entry(ent.key.clone())
                .and_modify(|node| {
                    node.mention_count += 1;
                    if !node.memory_ids.contains(&id) {
                        node.memory_ids.push(id.clone());
                    }
                    if decay.effective_strength > node.effective_strength {
                        node.effective_strength = decay.effective_strength;
                    }
                    if created_at < node.first_seen_at {
                        node.first_seen_at = created_at.clone();
                    }
                    if updated_at > node.last_seen_at {
                        node.last_seen_at = updated_at.clone();
                    }
                })
                .or_insert_with(|| MemoryEntityNode {
                    id: ent.key,
                    label: ent.label,
                    entity_type: ent.entity_type.to_string(),
                    scope: storage_scope.clone(),
                    mention_count: 1,
                    memory_ids: vec![id.clone()],
                    effective_strength: decay.effective_strength,
                    first_seen_at: created_at.clone(),
                    last_seen_at: updated_at.clone(),
                    has_conflict: false,
                });
        }

        let mut mem_triple_ids = Vec::new();
        let snippet: String = content.chars().take(120).collect();
        for triple in extracted_triples {
            let triple_id = format!(
                "trp_{}",
                short_hash(&[
                    &id,
                    &triple.subject.key,
                    &triple.predicate,
                    &triple.object.key
                ])
            );
            mem_triple_ids.push(triple_id.clone());
            let edge_key = format!(
                "edge_{}",
                short_hash(&[
                    &triple.subject.key,
                    &triple.predicate,
                    &triple.object.key,
                    "fact"
                ])
            );
            edge_map
                .entry(edge_key.clone())
                .and_modify(|edge| {
                    if !edge.memory_ids.contains(&id) {
                        edge.memory_ids.push(id.clone());
                    }
                    edge.weight = round4(edge.weight.max(decay.effective_strength));
                })
                .or_insert_with(|| MemoryGraphEdge {
                    id: edge_key,
                    source: triple.subject.key.clone(),
                    target: triple.object.key.clone(),
                    relation: triple.predicate.clone(),
                    kind: "fact".to_string(),
                    weight: decay.effective_strength,
                    memory_ids: vec![id.clone()],
                    explanation: format!(
                        "{} {} {} (source memory {})",
                        triple.subject.label, triple.predicate, triple.object.label, id
                    ),
                });

            triples_out.push(MemoryFactTriple {
                id: triple_id,
                memory_id: id.clone(),
                scope: storage_scope.clone(),
                subject_id: triple.subject.key,
                subject_label: triple.subject.label,
                predicate: triple.predicate,
                object_id: triple.object.key,
                object_label: triple.object.label,
                polarity: triple.polarity.to_string(),
                confidence: decay.base_confidence,
                effective_strength: decay.effective_strength,
                extracted_by: "deterministic_rules".to_string(),
                evidence_snippet: snippet.clone(),
            });
        }

        memories_out.push(MemoryWithDecay {
            id,
            content,
            category,
            r#type: mem_type,
            scope: storage_scope,
            pinned: decay.pinned,
            confidence: decay.base_confidence,
            source,
            created_at,
            updated_at,
            expires_at: decay.expires_at.clone(),
            decay,
            entity_ids: mem_entity_ids,
            triple_ids: mem_triple_ids,
            conflict_ids: Vec::new(),
        });
    }

    // Detect conflicts across active non-superseded memories
    let mut conflicts: Vec<MemoryGraphConflict> = Vec::new();
    let mut conflict_dedupe: BTreeSet<String> = BTreeSet::new();

    // Class A: Functional predicate value contradictions
    let mut functional_groups: BTreeMap<(String, String, String), Vec<&MemoryFactTriple>> =
        BTreeMap::new();
    for triple in &triples_out {
        if is_functional_predicate(&triple.predicate)
            && triple.polarity == "positive"
            && !superseded_ids.contains(&triple.memory_id)
        {
            functional_groups
                .entry((
                    triple.scope.clone(),
                    triple.subject_id.clone(),
                    triple.predicate.clone(),
                ))
                .or_default()
                .push(triple);
        }
    }
    for ((scope, subject_id, predicate), group) in functional_groups {
        let mut distinct_objects: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut subject_label = subject_id.clone();
        for triple in &group {
            subject_label = triple.subject_label.clone();
            distinct_objects
                .entry(triple.object_label.clone())
                .or_default()
                .push(triple.memory_id.clone());
        }
        if distinct_objects.len() > 1 {
            let mut memory_ids: Vec<String> = group.iter().map(|t| t.memory_id.clone()).collect();
            memory_ids.sort();
            memory_ids.dedup();
            let values: Vec<String> = distinct_objects.keys().cloned().collect();
            let conflict_id = format!(
                "cnf_{}",
                short_hash(&[
                    "attr",
                    &scope,
                    &subject_id,
                    &predicate,
                    &memory_ids.join(",")
                ])
            );
            if conflict_dedupe.insert(conflict_id.clone()) {
                let is_dismissed = dismissed.contains(&conflict_id);
                conflicts.push(MemoryGraphConflict {
                    conflict_id: conflict_id.clone(),
                    kind: "attribute_conflict".to_string(),
                    scope: scope.clone(),
                    subject: subject_label.clone(),
                    predicate: predicate.clone(),
                    memory_ids: memory_ids.clone(),
                    values: values.clone(),
                    severity: "high".to_string(),
                    explanation: format!(
                        "{} has conflicting values for `{}` in scope `{}`: {}",
                        subject_label,
                        predicate,
                        scope,
                        values.join(" vs ")
                    ),
                    dismissed: is_dismissed,
                });
                if !is_dismissed {
                    if let Some(node) = node_map.get_mut(&subject_id) {
                        node.has_conflict = true;
                    }
                    // Add contradicts edges between conflicting object nodes
                    let object_ids: Vec<String> = group
                        .iter()
                        .map(|t| t.object_id.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    for pair in object_ids.windows(2) {
                        if let Some(n) = node_map.get_mut(&pair[0]) {
                            n.has_conflict = true;
                        }
                        if let Some(n) = node_map.get_mut(&pair[1]) {
                            n.has_conflict = true;
                        }
                        let eid =
                            format!("edge_{}", short_hash(&[&pair[0], "contradicts", &pair[1]]));
                        edge_map
                            .entry(eid.clone())
                            .or_insert_with(|| MemoryGraphEdge {
                                id: eid,
                                source: pair[0].clone(),
                                target: pair[1].clone(),
                                relation: format!("contradicts:{predicate}"),
                                kind: "contradicts".to_string(),
                                weight: 1.0,
                                memory_ids: memory_ids.clone(),
                                explanation: format!(
                                    "Conflicting `{}` assertions: {}",
                                    predicate,
                                    values.join(" vs ")
                                ),
                            });
                    }
                }
            }
        }
    }

    // Class B: Polarity contradictions (positive vs negative on same subject & object)
    struct PolarityGroup {
        pos_ids: Vec<String>,
        neg_ids: Vec<String>,
        subj_label: String,
        obj_label: String,
    }
    let mut polarity_groups: BTreeMap<(String, String, String), PolarityGroup> = BTreeMap::new();
    for triple in &triples_out {
        if superseded_ids.contains(&triple.memory_id) {
            continue;
        }
        let entry = polarity_groups
            .entry((
                triple.scope.clone(),
                triple.subject_id.clone(),
                triple.object_id.clone(),
            ))
            .or_insert_with(|| PolarityGroup {
                pos_ids: Vec::new(),
                neg_ids: Vec::new(),
                subj_label: triple.subject_label.clone(),
                obj_label: triple.object_label.clone(),
            });
        if triple.polarity == "negative" {
            entry.neg_ids.push(triple.memory_id.clone());
        } else {
            entry.pos_ids.push(triple.memory_id.clone());
        }
    }
    for (
        (scope, subject_id, object_id),
        PolarityGroup {
            pos_ids,
            neg_ids,
            subj_label,
            obj_label,
        },
    ) in polarity_groups
    {
        if !pos_ids.is_empty() && !neg_ids.is_empty() {
            let mut memory_ids = pos_ids;
            memory_ids.extend(neg_ids);
            memory_ids.sort();
            memory_ids.dedup();
            let conflict_id = format!(
                "cnf_{}",
                short_hash(&[
                    "polarity",
                    &scope,
                    &subject_id,
                    &object_id,
                    &memory_ids.join(",")
                ])
            );
            if conflict_dedupe.insert(conflict_id.clone()) {
                let is_dismissed = dismissed.contains(&conflict_id);
                conflicts.push(MemoryGraphConflict {
                    conflict_id: conflict_id.clone(),
                    kind: "polarity_conflict".to_string(),
                    scope: scope.clone(),
                    subject: subj_label.clone(),
                    predicate: "polarity".to_string(),
                    memory_ids: memory_ids.clone(),
                    values: vec![format!("use/prefer {obj_label}"), format!("avoid {obj_label}")],
                    severity: "high".to_string(),
                    explanation: format!(
                        "Polarity contradiction on `{obj_label}` in scope `{scope}`: both positive endorsement and negative avoidance exist."
                    ),
                    dismissed: is_dismissed,
                });
                if !is_dismissed {
                    if let Some(node) = node_map.get_mut(&object_id) {
                        node.has_conflict = true;
                    }
                    let eid = format!(
                        "edge_{}",
                        short_hash(&[&subject_id, "contradicts", &object_id])
                    );
                    edge_map
                        .entry(eid.clone())
                        .or_insert_with(|| MemoryGraphEdge {
                            id: eid,
                            source: subject_id.clone(),
                            target: object_id.clone(),
                            relation: "contradicts:polarity".to_string(),
                            kind: "contradicts".to_string(),
                            weight: 1.0,
                            memory_ids,
                            explanation: format!(
                                "Both positive and negative stances recorded for {obj_label}"
                            ),
                        });
                }
            }
        }
    }

    // Class C: Legacy conflict-key collisions not already captured above
    let mut legacy_groups: BTreeMap<(String, String), Vec<&MemoryWithDecay>> = BTreeMap::new();
    for mem in &memories_out {
        if superseded_ids.contains(&mem.id) || mem.decay.expired {
            continue;
        }
        let key = memory_conflict_key(&mem.content, &mem.category);
        if !key.is_empty() {
            legacy_groups
                .entry((mem.scope.clone(), key))
                .or_default()
                .push(mem);
        }
    }
    for ((scope, key), group) in legacy_groups {
        if group.len() < 2 {
            continue;
        }
        let mut memory_ids: Vec<String> = group.iter().map(|m| m.id.clone()).collect();
        memory_ids.sort();
        memory_ids.dedup();
        let already_covered = conflicts
            .iter()
            .any(|existing| existing.memory_ids == memory_ids);
        if already_covered {
            continue;
        }
        let conflict_id = format!(
            "cnf_{}",
            short_hash(&["legacy", &scope, &key, &memory_ids.join(",")])
        );
        if conflict_dedupe.insert(conflict_id.clone()) {
            let is_dismissed = dismissed.contains(&conflict_id);
            let values: Vec<String> = group
                .iter()
                .map(|m| m.content.chars().take(60).collect())
                .collect();
            conflicts.push(MemoryGraphConflict {
                conflict_id,
                kind: "legacy_key".to_string(),
                scope: scope.clone(),
                subject: key.clone(),
                predicate: "conflict_key".to_string(),
                memory_ids,
                values,
                severity: "medium".to_string(),
                explanation: format!(
                    "Multiple active memories share conflict key `{key}` in scope `{scope}`."
                ),
                dismissed: is_dismissed,
            });
        }
    }

    // Attach conflict IDs to memories
    for conflict in &conflicts {
        if conflict.dismissed {
            continue;
        }
        for mem in &mut memories_out {
            if conflict.memory_ids.contains(&mem.id)
                && !mem.conflict_ids.contains(&conflict.conflict_id)
            {
                mem.conflict_ids.push(conflict.conflict_id.clone());
            }
        }
    }

    // Summary stats
    let total_memories = memories_out.len();
    let pinned_memories = memories_out.iter().filter(|m| m.decay.pinned).count();
    let fading_memories = memories_out
        .iter()
        .filter(|m| m.decay.tier == "fading")
        .count();
    let stale_or_expired_memories = memories_out
        .iter()
        .filter(|m| matches!(m.decay.tier.as_str(), "stale" | "expired"))
        .count();
    let active_memories = total_memories.saturating_sub(stale_or_expired_memories);
    let open_conflict_count = conflicts.iter().filter(|c| !c.dismissed).count();
    let average_strength = if total_memories == 0 {
        0.0
    } else {
        round4(
            memories_out
                .iter()
                .map(|m| m.decay.effective_strength)
                .sum::<f64>()
                / (total_memories as f64),
        )
    };

    let nodes: Vec<MemoryEntityNode> = node_map.into_values().collect();
    let edges: Vec<MemoryGraphEdge> = edge_map.into_values().collect();

    MemoryGraphSnapshot {
        ok: true,
        schema_version: MEMORY_GRAPH_SCHEMA_VERSION.to_string(),
        generated_at,
        summary: MemoryGraphSummary {
            total_memories,
            active_memories,
            fading_memories,
            stale_or_expired_memories,
            pinned_memories,
            entity_count: nodes.len(),
            triple_count: triples_out.len(),
            edge_count: edges.len(),
            open_conflict_count,
            average_strength,
        },
        nodes,
        edges,
        triples: triples_out,
        conflicts,
        memories: memories_out,
        supersedes: persisted.supersedes,
    }
}

fn persist_graph_state(
    root: &Path,
    snapshot: &MemoryGraphSnapshot,
    state: &PersistedGraphState,
) -> Result<(), AppError> {
    let payload = json!({
        "schemaVersion": MEMORY_GRAPH_SCHEMA_VERSION,
        "generatedAt": snapshot.generated_at,
        "summary": snapshot.summary,
        "nodeCount": snapshot.nodes.len(),
        "tripleCount": snapshot.triples.len(),
        "supersedes": state.supersedes,
        "dismissedConflictIds": state.dismissed_conflict_ids,
        "accessCounts": state.access_counts,
    });
    write_json_atomic(root, &memory_graph_file(root), &payload)
}

/// Rebuilds and atomically persists `.memory/graph.json` under the file lock + mutation fence.
pub fn rebuild_memory_graph(
    root: &Path,
    clock: &dyn Clock,
) -> Result<MemoryGraphSnapshot, AppError> {
    let snapshot = build_memory_graph(root, "", true, 1.0, clock);
    let _file = FileLockGuard::acquire(&memory_lock_path(root), true)
        .map_err(|error| AppError::invalid_payload(error.to_string()))?;
    let state = load_persisted_state(root);
    persist_graph_state(root, &snapshot, &state)?;
    Ok(snapshot)
}

/// Resolves a detected conflict atomically and records a `supersedes` provenance edge.
pub fn resolve_memory_conflict(
    root: &Path,
    request: &ConflictResolutionRequest,
    clock: &dyn Clock,
) -> Result<MemoryGraphSnapshot, AppError> {
    let conflict_id = request.conflict_id.trim();
    if conflict_id.is_empty() {
        return Err(AppError::invalid_payload("conflictId is required"));
    }
    let strategy = request.strategy.trim().to_ascii_lowercase();
    if !matches!(strategy.as_str(), "supersede" | "dismiss" | "merge") {
        return Err(AppError::invalid_payload(
            "strategy must be one of supersede, dismiss, merge",
        ));
    }

    let snapshot_before = build_memory_graph(root, "", true, 1.0, clock);
    let conflict = snapshot_before
        .conflicts
        .iter()
        .find(|c| c.conflict_id == conflict_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("Memory conflict not found"))?;

    let (now_iso, _) = now_utc(clock);
    let mut state = load_persisted_state(root);

    match strategy.as_str() {
        "dismiss" => {
            if !state.dismissed_conflict_ids.contains(&conflict.conflict_id) {
                state
                    .dismissed_conflict_ids
                    .push(conflict.conflict_id.clone());
            }
        }
        "supersede" => {
            let keep_id = request.keep_memory_id.trim();
            if keep_id.is_empty() || !conflict.memory_ids.iter().any(|id| id == keep_id) {
                return Err(AppError::invalid_payload(
                    "keepMemoryId must name one of the conflicting memories",
                ));
            }
            let to_remove: Vec<String> = if request.replace_ids.is_empty() {
                conflict
                    .memory_ids
                    .iter()
                    .filter(|id| id.as_str() != keep_id)
                    .cloned()
                    .collect()
            } else {
                request
                    .replace_ids
                    .iter()
                    .filter(|id| id.as_str() != keep_id && conflict.memory_ids.contains(id))
                    .cloned()
                    .collect()
            };
            for victim_id in &to_remove {
                let _ = memory_v3::delete_memory(victim_id, root, clock)?;
                state.supersedes.push(SupersedeRecord {
                    from_memory_id: keep_id.to_string(),
                    to_memory_id: victim_id.clone(),
                    conflict_id: conflict.conflict_id.clone(),
                    reason: format!(
                        "Superseded during conflict resolution ({})",
                        conflict.predicate
                    ),
                    resolved_at: now_iso.clone(),
                });
            }
            let counter = state.access_counts.entry(keep_id.to_string()).or_insert(0);
            *counter = counter.saturating_add(1);
        }
        "merge" => {
            let merged = request.merged_content.trim();
            if merged.is_empty() {
                return Err(AppError::invalid_payload(
                    "mergedContent is required for merge strategy",
                ));
            }
            let anchor_id = if !request.keep_memory_id.trim().is_empty()
                && conflict
                    .memory_ids
                    .iter()
                    .any(|id| id == request.keep_memory_id.trim())
            {
                request.keep_memory_id.trim().to_string()
            } else {
                conflict.memory_ids[0].clone()
            };
            let mut updates = Map::new();
            updates.insert("content".to_string(), Value::String(merged.to_string()));
            memory_v3::edit_memory(&anchor_id, &updates, root, clock)?;
            for victim_id in &conflict.memory_ids {
                if victim_id != &anchor_id {
                    let _ = memory_v3::delete_memory(victim_id, root, clock)?;
                    state.supersedes.push(SupersedeRecord {
                        from_memory_id: anchor_id.clone(),
                        to_memory_id: victim_id.clone(),
                        conflict_id: conflict.conflict_id.clone(),
                        reason: format!("Merged into {anchor_id} ({})", conflict.predicate),
                        resolved_at: now_iso.clone(),
                    });
                }
            }
        }
        _ => unreachable!(),
    }

    let updated = build_memory_graph_with_state(root, "", true, 1.0, clock, state.clone());
    persist_graph_state(root, &updated, &state)?;
    Ok(updated)
}

/// Builds an explainable provenance & temporal decay traceback for a single memory.
pub fn build_memory_traceback(
    root: &Path,
    memory_id: &str,
    clock: &dyn Clock,
) -> Result<MemoryTraceback, AppError> {
    let target_id = memory_id.trim();
    if target_id.is_empty() {
        return Err(AppError::invalid_payload("memoryId is required"));
    }
    let snapshot = build_memory_graph(root, "", true, 1.0, clock);
    let memory = snapshot
        .memories
        .iter()
        .find(|m| m.id == target_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("Memory not found"))?;

    let entities: Vec<MemoryEntityNode> = snapshot
        .nodes
        .iter()
        .filter(|n| memory.entity_ids.contains(&n.id))
        .cloned()
        .collect();
    let triples: Vec<MemoryFactTriple> = snapshot
        .triples
        .iter()
        .filter(|t| t.memory_id == target_id)
        .cloned()
        .collect();
    let conflicts: Vec<MemoryGraphConflict> = snapshot
        .conflicts
        .iter()
        .filter(|c| c.memory_ids.iter().any(|id| id == target_id))
        .cloned()
        .collect();
    let supersedes: Vec<SupersedeRecord> = snapshot
        .supersedes
        .iter()
        .filter(|s| s.from_memory_id == target_id)
        .cloned()
        .collect();
    let superseded_by: Vec<SupersedeRecord> = snapshot
        .supersedes
        .iter()
        .filter(|s| s.to_memory_id == target_id)
        .cloned()
        .collect();

    let mut linked_memories: Vec<LinkedMemorySummary> = Vec::new();
    let my_entities: BTreeSet<&str> = memory.entity_ids.iter().map(String::as_str).collect();
    for other in &snapshot.memories {
        if other.id == target_id {
            continue;
        }
        let shared: Vec<String> = other
            .entity_ids
            .iter()
            .filter(|eid| my_entities.contains(eid.as_str()) && eid.as_str() != "ent:person:user")
            .cloned()
            .collect();
        if !shared.is_empty() {
            linked_memories.push(LinkedMemorySummary {
                id: other.id.clone(),
                content: other.content.clone(),
                scope: other.scope.clone(),
                effective_strength: other.decay.effective_strength,
                shared_entities: shared,
            });
        }
    }

    let explanation = format!(
        "Strength {:.2} ({}) = base confidence {:.2} x decay {:.2} (age {:.1}d / half-life {:.0}d{}) + boost {:.2}; extracted {} entities and {} triples; {} conflict(s).",
        memory.decay.effective_strength,
        memory.decay.tier,
        memory.decay.base_confidence,
        memory.decay.decay_factor,
        memory.decay.age_days,
        memory.decay.half_life_days,
        if memory.decay.pinned { ", pinned" } else { "" },
        memory.decay.reinforcement_boost,
        entities.len(),
        triples.len(),
        conflicts.iter().filter(|c| !c.dismissed).count(),
    );

    Ok(MemoryTraceback {
        ok: true,
        memory_id: target_id.to_string(),
        decay: memory.decay.clone(),
        source_provenance: memory.source.clone(),
        memory,
        entities,
        triples,
        conflicts,
        supersedes,
        superseded_by,
        linked_memories,
        explanation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedClock(&'static str);
    impl Clock for FixedClock {
        fn now_iso(&self) -> String {
            self.0.to_string()
        }
    }

    #[test]
    fn exponential_decay_respects_half_life_pin_and_expiry() {
        let now = parse_timestamp("2026-12-16T00:00:00Z").unwrap();

        let todo_14d = json!({
            "content": "Ship Memory 2.0",
            "category": "todo",
            "type": "todo",
            "confidence": 1.0,
            "pinned": false,
            "updatedAt": "2026-12-02T00:00:00Z"
        });
        let info = compute_decay(&todo_14d, now, 0, 1.0);
        assert_eq!(info.half_life_days, 14.0);
        assert!((info.decay_factor - 0.5).abs() < 0.001);
        assert_eq!(info.tier, "active");

        let pinned = json!({
            "content": "Always use Rust",
            "category": "preference",
            "type": "preference",
            "confidence": 0.9,
            "pinned": true,
            "updatedAt": "2024-01-01T00:00:00Z"
        });
        let p_info = compute_decay(&pinned, now, 0, 1.0);
        assert_eq!(p_info.tier, "pinned");
        assert!(p_info.effective_strength >= 0.95);

        let expired = json!({
            "content": "Temporary token note",
            "category": "fact",
            "type": "fact",
            "confidence": 0.9,
            "pinned": false,
            "updatedAt": "2026-12-15T00:00:00Z",
            "expiresAt": "2026-12-15T12:00:00Z"
        });
        let e_info = compute_decay(&expired, now, 0, 1.0);
        assert!(e_info.expired);
        assert_eq!(e_info.tier, "expired");
        assert_eq!(e_info.effective_strength, 0.0);
    }

    #[test]
    fn graph_extracts_triples_detects_attribute_and_polarity_conflicts_and_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let clock = FixedClock("2026-12-16T08:00:00+00:00");

        let m1 = memory_v3::add_memory(
            "前端框架偏好使用 React 和 TypeScript",
            "global",
            "preference",
            "",
            "",
            "",
            None,
            0.95,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let m2 = memory_v3::add_memory(
            "前端框架改用 Vue",
            "global",
            "preference",
            "",
            "",
            "",
            None,
            0.90,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m3 = memory_v3::add_memory(
            "不要用 TypeScript 写构建脚本",
            "global",
            "instruction",
            "",
            "",
            "",
            None,
            0.85,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();

        let graph = build_memory_graph(root, "", true, 1.0, &clock);
        assert!(graph.ok);
        assert_eq!(graph.summary.total_memories, 3);
        assert!(graph.nodes.iter().any(|n| n.label == "React"));
        assert!(graph.nodes.iter().any(|n| n.label == "Vue"));
        assert!(graph.nodes.iter().any(|n| n.label == "TypeScript"));

        let attr_conflict = graph
            .conflicts
            .iter()
            .find(|c| c.kind == "attribute_conflict" && c.predicate == "prefers_framework")
            .expect("expected React vs Vue attribute conflict");
        assert_eq!(attr_conflict.memory_ids.len(), 2);

        let polarity_conflict = graph
            .conflicts
            .iter()
            .find(|c| c.kind == "polarity_conflict")
            .expect("expected TypeScript polarity conflict");
        assert!(!polarity_conflict.dismissed);

        let keep_id = m1["id"].as_str().unwrap().to_string();
        let drop_id = m2["id"].as_str().unwrap().to_string();
        let resolved = resolve_memory_conflict(
            root,
            &ConflictResolutionRequest {
                conflict_id: attr_conflict.conflict_id.clone(),
                strategy: "supersede".to_string(),
                keep_memory_id: keep_id.clone(),
                replace_ids: vec![drop_id.clone()],
                merged_content: String::new(),
            },
            &clock,
        )
        .unwrap();

        assert!(
            !resolved
                .conflicts
                .iter()
                .any(|c| c.predicate == "prefers_framework")
        );
        assert!(
            resolved
                .supersedes
                .iter()
                .any(|s| s.from_memory_id == keep_id && s.to_memory_id == drop_id)
        );

        let trace = build_memory_traceback(root, &keep_id, &clock).unwrap();
        assert_eq!(trace.supersedes.len(), 1);
        assert!(!trace.triples.is_empty());
        assert!(trace.explanation.contains("Strength"));
    }

    #[test]
    fn extracts_diverse_entities_scopes_decay_tiers_and_resolves_dismiss_and_merge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let clock = FixedClock("2026-12-16T08:00:00+00:00");

        // Exercise all category half-lives and decay tiers (fresh/active/fading/stale)
        assert_eq!(half_life_days_for_category("summary"), 45.0);
        assert_eq!(half_life_days_for_category("project"), 60.0);
        assert_eq!(half_life_days_for_category("artifact_ref"), 120.0);
        assert_eq!(half_life_days_for_category("instruction"), 365.0);
        assert_eq!(half_life_days_for_category("other"), 90.0);

        let now = parse_timestamp("2026-12-16T00:00:00Z").unwrap();
        let fading = compute_decay(
            &json!({
                "content": "Old task",
                "type": "todo",
                "confidence": 0.9,
                "updatedAt": "2026-11-25T00:00:00Z"
            }),
            now,
            1,
            1.0,
        );
        assert_eq!(fading.tier, "fading");
        let stale = compute_decay(
            &json!({
                "content": "Very old task",
                "type": "todo",
                "confidence": 0.8,
                "updatedAt": "2026-08-01T00:00:00Z"
            }),
            now,
            0,
            0.0, // invalid scale falls back to 1.0
        );
        assert_eq!(stale.tier, "stale");
        assert_eq!(stale.half_life_days, 14.0);

        // Diverse extraction patterns: name, timezone, language, theme, answer style,
        // project mention, Go special case, database, backticks, fallback concept, scopes
        let m_profile = memory_v3::add_memory(
            "Call me Alex, timezone: Asia/Shanghai, prefer Chinese concise dark mode and `cargo_nextest`",
            "global",
            "preference",
            "",
            "",
            "",
            None,
            0.95,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_lang_en = memory_v3::add_memory(
            "Please answer in English with detailed light theme",
            "global",
            "preference",
            "",
            "",
            "",
            None,
            0.9,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_proj = memory_v3::add_memory(
            "Project alpha uses Go 服务 with Rust and PostgreSQL",
            "global",
            "project",
            "",
            "",
            "",
            None,
            0.9,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_proj_db = memory_v3::add_memory(
            "Project alpha uses SQLite for local cache",
            "global",
            "project",
            "",
            "",
            "",
            None,
            0.85,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_scoped_proj = memory_v3::add_memory(
            "Release checklist needs manual signoff",
            "project:atlas",
            "todo",
            "",
            "",
            "",
            None,
            0.8,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_scoped_skill = memory_v3::add_memory(
            "Keep summaries short",
            "skill:reviewer",
            "instruction",
            "",
            "",
            "",
            None,
            0.85,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();
        let _m_scoped_auto = memory_v3::add_memory(
            "Nightly digest note",
            "automation:nightly",
            "fact",
            "",
            "",
            "",
            None,
            0.85,
            "",
            false,
            root,
            &clock,
        )
        .unwrap();

        // Scope filter & include_decayed=false
        let scoped = build_memory_graph(root, "project:atlas", false, 1.0, &clock);
        assert_eq!(scoped.summary.total_memories, 1);

        // Rebuild persists .memory/graph.json
        let rebuilt = rebuild_memory_graph(root, &clock).unwrap();
        assert!(memory_graph_file(root).is_file());
        assert!(rebuilt.nodes.iter().any(|n| n.label == "Alex"));
        assert!(rebuilt.nodes.iter().any(|n| n.label == "Asia/Shanghai"));
        assert!(rebuilt.nodes.iter().any(|n| n.label == "Go"));
        assert!(rebuilt.nodes.iter().any(|n| n.label == "cargo_nextest"));

        // Validation errors on resolve & traceback
        assert!(
            resolve_memory_conflict(
                root,
                &ConflictResolutionRequest {
                    conflict_id: "".to_string(),
                    strategy: "dismiss".to_string(),
                    keep_memory_id: String::new(),
                    replace_ids: Vec::new(),
                    merged_content: String::new(),
                },
                &clock,
            )
            .is_err()
        );
        assert!(
            resolve_memory_conflict(
                root,
                &ConflictResolutionRequest {
                    conflict_id: "cnf_missing".to_string(),
                    strategy: "invalid".to_string(),
                    keep_memory_id: String::new(),
                    replace_ids: Vec::new(),
                    merged_content: String::new(),
                },
                &clock,
            )
            .is_err()
        );
        assert!(
            resolve_memory_conflict(
                root,
                &ConflictResolutionRequest {
                    conflict_id: "cnf_missing".to_string(),
                    strategy: "dismiss".to_string(),
                    keep_memory_id: String::new(),
                    replace_ids: Vec::new(),
                    merged_content: String::new(),
                },
                &clock,
            )
            .is_err()
        );
        assert!(build_memory_traceback(root, "", &clock).is_err());
        assert!(build_memory_traceback(root, "mem_missing", &clock).is_err());

        // Dismiss language conflict and verify dismissed flag updates immediately
        let lang_conflict = rebuilt
            .conflicts
            .iter()
            .find(|c| c.predicate == "language")
            .expect("expected Chinese vs English conflict");
        let after_dismiss = resolve_memory_conflict(
            root,
            &ConflictResolutionRequest {
                conflict_id: lang_conflict.conflict_id.clone(),
                strategy: "dismiss".to_string(),
                keep_memory_id: String::new(),
                replace_ids: Vec::new(),
                merged_content: String::new(),
            },
            &clock,
        )
        .unwrap();
        assert!(
            after_dismiss
                .conflicts
                .iter()
                .find(|c| c.conflict_id == lang_conflict.conflict_id)
                .is_some_and(|c| c.dismissed)
        );

        // Merge database conflict (PostgreSQL vs SQLite on project alpha)
        let db_conflict = after_dismiss
            .conflicts
            .iter()
            .find(|c| c.predicate == "uses_database")
            .expect("expected PostgreSQL vs SQLite conflict");
        assert!(
            resolve_memory_conflict(
                root,
                &ConflictResolutionRequest {
                    conflict_id: db_conflict.conflict_id.clone(),
                    strategy: "merge".to_string(),
                    keep_memory_id: String::new(),
                    replace_ids: Vec::new(),
                    merged_content: String::new(),
                },
                &clock,
            )
            .is_err()
        );
        let after_merge = resolve_memory_conflict(
            root,
            &ConflictResolutionRequest {
                conflict_id: db_conflict.conflict_id.clone(),
                strategy: "merge".to_string(),
                keep_memory_id: db_conflict.memory_ids[0].clone(),
                replace_ids: Vec::new(),
                merged_content: "Project alpha uses PostgreSQL as primary store".to_string(),
            },
            &clock,
        )
        .unwrap();
        assert!(
            !after_merge
                .conflicts
                .iter()
                .any(|c| c.predicate == "uses_database")
        );
        assert!(!after_merge.supersedes.is_empty());

        // Traceback with linked memories
        let profile_id = m_profile["id"].as_str().unwrap();
        let trace = build_memory_traceback(root, profile_id, &clock).unwrap();
        assert!(trace.ok);
        assert!(!trace.entities.is_empty());
    }
}

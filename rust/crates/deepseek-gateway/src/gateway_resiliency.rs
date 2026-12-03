//! Native request scheduler and durable retry queue (`gateway_resiliency`).
//!
//! Mirrors `deepseek_infra/infra/gateway/scheduler.py` and `resiliency.py`:
//! - In-memory priority admission controller (interactive > agent > background)
//! - Token-bucket rate limiting + bounded queue backpressure (fast `503` shed)
//! - Durable `.scheduler/scheduler.sqlite3` dead-letter queue on shed / terminal infra errors
//! - Exponential backoff retry + durable `.request-queue/queue.sqlite3` attempt tracking
//! - All `.dot-dir` writes are gated on `DEEPSEEK_RUNTIME_MODE=python_disabled` so default/shadow
//!   modes respect `one_table_one_authoritative_writer`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deepseek_policy::context_manager::stable_json_dumps;
use deepseek_policy::core_utils::python_truthy;
use deepseek_policy::entropy::{Entropy, SystemEntropy};
use deepseek_policy::mutation_gate;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::chat_execution::ChatExecutionError;
use crate::scheduler_routes::{
    Settings as SchedulerRouteSettings, current_dlq_status_for, env_bool, env_float_clamped,
    env_int_clamped, load_settings as load_route_settings, python_path_str, python_round_ndigits,
    runtime_root,
};

pub(crate) const PRIORITY_INTERACTIVE: i64 = 0;
pub(crate) const PRIORITY_AGENT: i64 = 10;
pub(crate) const PRIORITY_BACKGROUND: i64 = 20;

const DLQ_TABLE: &str = "scheduler_dead_letters";
const REQUEST_QUEUE_TABLE: &str = "request_queue_items";

#[derive(Clone, Debug, PartialEq, Eq)]
struct SchedulerKey {
    root: PathBuf,
    enabled: bool,
    max_concurrency: usize,
    max_queue_depth: usize,
    rate_milli: u64,
    rate_burst: usize,
    acquire_timeout_milli: u64,
    dlq_enabled: bool,
    dlq_max_rows: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct SchedulerConfig {
    pub(crate) enabled: bool,
    pub(crate) max_concurrency: usize,
    pub(crate) max_queue_depth: usize,
    pub(crate) rate_per_second: f64,
    pub(crate) rate_burst: usize,
    pub(crate) acquire_timeout_seconds: f64,
    pub(crate) dlq_enabled: bool,
    pub(crate) dlq_max_rows: i64,
}

impl SchedulerConfig {
    pub(crate) fn from_env() -> Self {
        let route: SchedulerRouteSettings = load_route_settings();
        Self {
            enabled: route.enabled,
            max_concurrency: route.max_concurrency.max(1) as usize,
            max_queue_depth: route.max_queue_depth.max(1) as usize,
            rate_per_second: route.rate.max(0.0),
            rate_burst: route.burst_capacity.max(1) as usize,
            acquire_timeout_seconds: env_float_clamped(
                "SCHEDULER_ACQUIRE_TIMEOUT_SECONDS",
                30.0,
                0.0,
                3600.0,
            ),
            dlq_enabled: route.dlq_enabled,
            dlq_max_rows: env_int_clamped("SCHEDULER_DLQ_MAX_ROWS", 500, 10, 100_000),
        }
    }

    fn key(&self, root: &Path) -> SchedulerKey {
        SchedulerKey {
            root: root.to_path_buf(),
            enabled: self.enabled,
            max_concurrency: self.max_concurrency,
            max_queue_depth: self.max_queue_depth,
            rate_milli: (self.rate_per_second * 1000.0).round() as u64,
            rate_burst: self.rate_burst,
            acquire_timeout_milli: (self.acquire_timeout_seconds * 1000.0).round() as u64,
            dlq_enabled: self.dlq_enabled,
            dlq_max_rows: self.dlq_max_rows,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RequestQueueConfig {
    pub(crate) enabled: bool,
    pub(crate) max_attempts: usize,
    pub(crate) initial_backoff_seconds: f64,
    pub(crate) max_backoff_seconds: f64,
}

impl RequestQueueConfig {
    pub(crate) fn from_env() -> Self {
        Self {
            enabled: env_bool("GATEWAY_REQUEST_QUEUE_ENABLED", true),
            max_attempts: env_int_clamped("GATEWAY_REQUEST_QUEUE_MAX_ATTEMPTS", 6, 1, 20).max(1)
                as usize,
            initial_backoff_seconds: env_float_clamped(
                "GATEWAY_REQUEST_QUEUE_INITIAL_BACKOFF_SECONDS",
                2.0,
                0.0,
                60.0,
            ),
            max_backoff_seconds: env_float_clamped(
                "GATEWAY_REQUEST_QUEUE_MAX_BACKOFF_SECONDS",
                120.0,
                0.0,
                600.0,
            ),
        }
    }
}

struct TokenBucket {
    rate: f64,
    capacity: usize,
    tokens: f64,
    timestamp: Instant,
}

impl TokenBucket {
    fn new(rate_per_second: f64, burst: usize) -> Self {
        let capacity = burst.max(1);
        Self {
            rate: rate_per_second.max(0.0),
            capacity,
            tokens: capacity as f64,
            timestamp: Instant::now(),
        }
    }

    fn refill(&mut self, now: Instant) {
        if self.rate <= 0.0 {
            return;
        }
        let elapsed = now.saturating_duration_since(self.timestamp).as_secs_f64();
        self.timestamp = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity as f64);
    }

    fn try_take(&mut self) -> bool {
        if self.rate <= 0.0 {
            return true;
        }
        self.refill(Instant::now());
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn available(&mut self) -> f64 {
        if self.rate <= 0.0 {
            return self.capacity as f64;
        }
        self.refill(Instant::now());
        python_round_ndigits(self.tokens, 3)
    }

    fn next_token_wait(&self) -> Duration {
        if self.rate <= 0.0 || self.tokens >= 1.0 {
            return Duration::from_millis(5);
        }
        let secs = ((1.0 - self.tokens) / self.rate).clamp(0.005, 0.05);
        Duration::from_secs_f64(secs)
    }
}

struct SchedulerInner {
    config: SchedulerConfig,
    bucket: TokenBucket,
    seq: u64,
    waiters: BinaryHeap<Reverse<(i64, u64)>>,
    in_flight: usize,
    waiting: usize,
    admitted: u64,
    shed: u64,
    timed_out: u64,
    cancelled: u64,
    rate_waits: u64,
    peak_in_flight: usize,
    by_priority: BTreeMap<i64, u64>,
}

impl SchedulerInner {
    fn new(config: SchedulerConfig) -> Self {
        let bucket = TokenBucket::new(config.rate_per_second, config.rate_burst);
        Self {
            config,
            bucket,
            seq: 0,
            waiters: BinaryHeap::new(),
            in_flight: 0,
            waiting: 0,
            admitted: 0,
            shed: 0,
            timed_out: 0,
            cancelled: 0,
            rate_waits: 0,
            peak_in_flight: 0,
            by_priority: BTreeMap::new(),
        }
    }

    fn snapshot(&mut self) -> Value {
        let mut priority_map = Map::new();
        for (priority, count) in &self.by_priority {
            priority_map.insert(priority.to_string(), json!(count));
        }
        json!({
            "enabled": self.config.enabled,
            "inFlight": self.in_flight,
            "waiting": self.waiting,
            "maxConcurrency": self.config.max_concurrency,
            "maxQueueDepth": self.config.max_queue_depth,
            "ratePerSecond": self.config.rate_per_second,
            "rateBurst": self.bucket.capacity,
            "availableTokens": self.bucket.available(),
            "admitted": self.admitted,
            "shed": self.shed,
            "timedOut": self.timed_out,
            "cancelled": self.cancelled,
            "rateLimitedWaits": self.rate_waits,
            "peakInFlight": self.peak_in_flight,
            "byPriority": Value::Object(priority_map),
        })
    }
}

pub(crate) struct RequestScheduler {
    root: PathBuf,
    inner: Mutex<SchedulerInner>,
    notify: Notify,
}

impl RequestScheduler {
    pub(crate) fn new(root: PathBuf, config: SchedulerConfig) -> Arc<Self> {
        Arc::new(Self {
            root,
            inner: Mutex::new(SchedulerInner::new(config)),
            notify: Notify::new(),
        })
    }

    pub(crate) fn snapshot(&self) -> Value {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    fn try_enqueue(&self, priority: i64) -> Option<(i64, u64)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.waiting + guard.in_flight >= guard.config.max_queue_depth {
            guard.shed += 1;
            return None;
        }
        guard.seq = guard.seq.saturating_add(1);
        let ticket = (priority, guard.seq);
        guard.waiters.push(Reverse(ticket));
        guard.waiting += 1;
        Some(ticket)
    }

    fn try_admit(
        self: &Arc<Self>,
        ticket: (i64, u64),
        priority: i64,
        kind: &str,
        key: &str,
    ) -> Result<SchedulerLease, Duration> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at_head = guard.waiters.peek().is_some_and(|head| head.0 == ticket);
        if at_head && guard.in_flight < guard.config.max_concurrency {
            if guard.bucket.try_take() {
                let _ = guard.waiters.pop();
                guard.waiting = guard.waiting.saturating_sub(1);
                guard.in_flight += 1;
                guard.admitted += 1;
                let count = guard.by_priority.entry(priority).or_insert(0);
                *count += 1;
                guard.peak_in_flight = guard.peak_in_flight.max(guard.in_flight);
                let dlq_enabled = guard.config.dlq_enabled;
                let dlq_max_rows = guard.config.dlq_max_rows;
                return Ok(SchedulerLease {
                    scheduler: Arc::clone(self),
                    kind: kind.to_string(),
                    key: key.to_string(),
                    priority,
                    dlq_enabled,
                    dlq_max_rows,
                    infra_failure: None,
                    released: false,
                });
            }
            guard.rate_waits += 1;
            Err(guard.bucket.next_token_wait())
        } else {
            Err(Duration::from_millis(50))
        }
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        priority: i64,
        kind: &str,
        key: &str,
    ) -> Result<Option<SchedulerLease>, ChatExecutionError> {
        let (enabled, timeout_secs, dlq_enabled, dlq_max_rows) = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                guard.config.enabled,
                guard.config.acquire_timeout_seconds,
                guard.config.dlq_enabled,
                guard.config.dlq_max_rows,
            )
        };
        if !enabled {
            return Ok(None);
        }

        let Some(ticket) = self.try_enqueue(priority) else {
            let root = self.root.clone();
            let _ = tokio::task::spawn_blocking(move || {
                record_dead_letter(
                    &root,
                    dlq_enabled,
                    dlq_max_rows,
                    DeadLetterInput {
                        kind: "admission",
                        key: "",
                        reason: "backpressure_shed",
                        attempts: 0,
                        priority,
                        detail: "",
                    },
                );
            })
            .await;
            return Err(ChatExecutionError::SchedulerOverloaded);
        };

        let mut waiter_guard = WaiterGuard {
            scheduler: Arc::clone(self),
            ticket,
            active: true,
        };

        let deadline = if timeout_secs > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(timeout_secs))
        } else {
            None
        };

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register interest before re-checking state so a concurrent release cannot be missed.
            notified.as_mut().enable();

            let next_wait = match self.try_admit(ticket, priority, kind, key) {
                Ok(lease) => {
                    waiter_guard.active = false;
                    return Ok(Some(lease));
                }
                Err(delay) => delay,
            };

            if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    waiter_guard.mark_timed_out();
                    return Err(ChatExecutionError::SchedulerTimeout);
                }
                let remaining = deadline.saturating_duration_since(now);
                let _ = tokio::time::timeout(remaining.min(next_wait), notified).await;
            } else {
                let _ = tokio::time::timeout(next_wait, notified).await;
            }
        }
    }

    fn release_slot(&self) {
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight = guard.in_flight.saturating_sub(1);
        }
        self.notify.notify_waiters();
    }
}

struct WaiterGuard {
    scheduler: Arc<RequestScheduler>,
    ticket: (i64, u64),
    active: bool,
}

impl WaiterGuard {
    fn mark_timed_out(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        {
            let mut guard = self
                .scheduler
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = guard.waiters.len();
            guard.waiters.retain(|entry| entry.0 != self.ticket);
            if guard.waiters.len() < before {
                guard.waiting = guard.waiting.saturating_sub(1);
                guard.timed_out += 1;
            }
        }
        self.scheduler.notify.notify_waiters();
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        {
            let mut guard = self
                .scheduler
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = guard.waiters.len();
            guard.waiters.retain(|entry| entry.0 != self.ticket);
            if guard.waiters.len() < before {
                guard.waiting = guard.waiting.saturating_sub(1);
                guard.cancelled += 1;
            }
        }
        self.scheduler.notify.notify_waiters();
    }
}

pub(crate) struct SchedulerLease {
    scheduler: Arc<RequestScheduler>,
    kind: String,
    key: String,
    priority: i64,
    dlq_enabled: bool,
    dlq_max_rows: i64,
    infra_failure: Option<(String, i64)>,
    released: bool,
}

impl SchedulerLease {
    fn set_infra_failure(&mut self, reason: String, attempts: i64) {
        self.infra_failure = Some((reason, attempts));
    }

    async fn finish(mut self) {
        self.released = true;
        self.scheduler.release_slot();
        if let Some((reason, attempts)) = self.infra_failure.take() {
            let root = self.scheduler.root.clone();
            let dlq_enabled = self.dlq_enabled;
            let dlq_max_rows = self.dlq_max_rows;
            let kind = self.kind.clone();
            let key = self.key.clone();
            let priority = self.priority;
            let _ = tokio::task::spawn_blocking(move || {
                record_dead_letter(
                    &root,
                    dlq_enabled,
                    dlq_max_rows,
                    DeadLetterInput {
                        kind: &kind,
                        key: &key,
                        reason: &reason,
                        attempts,
                        priority,
                        detail: "",
                    },
                );
            })
            .await;
        }
    }
}

impl Drop for SchedulerLease {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            self.scheduler.release_slot();
        }
    }
}

struct CachedScheduler {
    key: SchedulerKey,
    scheduler: Arc<RequestScheduler>,
}

static SCHEDULER_REGISTRY: OnceLock<Mutex<Option<CachedScheduler>>> = OnceLock::new();

pub(crate) fn scheduler_for_env() -> Arc<RequestScheduler> {
    let root = runtime_root();
    let config = SchedulerConfig::from_env();
    let key = config.key(&root);
    let cell = SCHEDULER_REGISTRY.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = guard.as_ref() {
        if cached.key == key {
            return Arc::clone(&cached.scheduler);
        }
    }
    let created = RequestScheduler::new(root, config);
    *guard = Some(CachedScheduler {
        key,
        scheduler: Arc::clone(&created),
    });
    created
}

pub(crate) fn live_scheduler_snapshot(route_settings: &SchedulerRouteSettings) -> Value {
    let root = runtime_root();
    let config = SchedulerConfig {
        enabled: route_settings.enabled,
        max_concurrency: route_settings.max_concurrency.max(1) as usize,
        max_queue_depth: route_settings.max_queue_depth.max(1) as usize,
        rate_per_second: route_settings.rate.max(0.0),
        rate_burst: route_settings.burst_capacity.max(1) as usize,
        acquire_timeout_seconds: env_float_clamped(
            "SCHEDULER_ACQUIRE_TIMEOUT_SECONDS",
            30.0,
            0.0,
            3600.0,
        ),
        dlq_enabled: route_settings.dlq_enabled,
        dlq_max_rows: env_int_clamped("SCHEDULER_DLQ_MAX_ROWS", 500, 10, 100_000),
    };
    let key = config.key(&root);
    let cell = SCHEDULER_REGISTRY.get_or_init(|| Mutex::new(None));
    let guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = guard.as_ref() {
        if cached.key == key {
            return cached.scheduler.snapshot();
        }
    }
    drop(guard);
    RequestScheduler::new(root, config).snapshot()
}

pub(crate) fn scheduler_status(root: &Path) -> Value {
    let route_settings = load_route_settings();
    let mut snapshot = live_scheduler_snapshot(&route_settings);
    let dlq = current_dlq_status_for(root, &route_settings);
    if let Value::Object(fields) = &mut snapshot {
        fields.insert("deadLetterQueue".to_string(), dlq);
    }
    snapshot
}

pub(crate) fn priority_for_payload(payload: &Value) -> i64 {
    let Some(obj) = payload.as_object() else {
        return PRIORITY_INTERACTIVE;
    };
    if obj.get("background") == Some(&Value::Bool(true)) {
        return PRIORITY_BACKGROUND;
    }
    let capability = obj
        .get("capability")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !capability.is_empty() && capability != "full" {
        return PRIORITY_AGENT;
    }
    PRIORITY_INTERACTIVE
}

pub(crate) fn is_retryable_error(error: &ChatExecutionError) -> bool {
    match error {
        ChatExecutionError::UpstreamUnreachable => true,
        ChatExecutionError::UpstreamStatus { status } => {
            matches!(status, 408 | 425 | 429 | 502 | 503 | 504)
        }
        ChatExecutionError::MissingUpstreamCredential
        | ChatExecutionError::InvalidUpstreamUrl
        | ChatExecutionError::UpstreamMalformed
        | ChatExecutionError::NoAnswer
        | ChatExecutionError::SchedulerOverloaded
        | ChatExecutionError::SchedulerTimeout => false,
    }
}

pub(crate) fn is_infra_dlq_error(error: &ChatExecutionError) -> bool {
    match error {
        ChatExecutionError::UpstreamUnreachable => true,
        ChatExecutionError::UpstreamStatus { status } => {
            matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
        }
        ChatExecutionError::MissingUpstreamCredential
        | ChatExecutionError::InvalidUpstreamUrl
        | ChatExecutionError::UpstreamMalformed
        | ChatExecutionError::NoAnswer
        | ChatExecutionError::SchedulerOverloaded
        | ChatExecutionError::SchedulerTimeout => false,
    }
}

pub(crate) fn failure_reason(error: &ChatExecutionError) -> String {
    match error {
        ChatExecutionError::UpstreamStatus { status } => format!("HTTP {status}"),
        ChatExecutionError::UpstreamUnreachable => "UpstreamUnreachable".to_string(),
        other => other.code().to_string(),
    }
}

pub(crate) fn retry_delay_seconds(attempt: usize, initial: f64, maximum: f64) -> f64 {
    let initial = initial.max(0.0);
    let maximum = maximum.max(0.0);
    if initial <= 0.0 || maximum <= 0.0 {
        return 0.0;
    }
    let shift = i32::try_from(attempt.saturating_sub(1).min(20)).unwrap_or(20);
    (initial * 2_f64.powi(shift)).min(maximum)
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_secs_f64())
        .unwrap_or(0.0)
}

fn clip_str(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().take(max_chars) {
        out.push(ch);
    }
    out
}

pub(crate) struct DeadLetterInput<'a> {
    pub(crate) kind: &'a str,
    pub(crate) key: &'a str,
    pub(crate) reason: &'a str,
    pub(crate) attempts: i64,
    pub(crate) priority: i64,
    pub(crate) detail: &'a str,
}

static DLQ_SQLITE_LOCK: Mutex<()> = Mutex::new(());
static QUEUE_SQLITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn record_dead_letter(
    root: &Path,
    dlq_enabled: bool,
    dlq_max_rows: i64,
    entry: DeadLetterInput<'_>,
) {
    if !crate::may_write_native_store("scheduler_dlq_store") || !dlq_enabled {
        return;
    }
    let Ok(_scope) = mutation_gate::mutation_scope(None, root) else {
        return;
    };
    let Ok(_lock) = DLQ_SQLITE_LOCK.lock() else {
        return;
    };
    let dir = root.join(".scheduler");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(conn) = Connection::open(dir.join("scheduler.sqlite3")) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(10));
    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS {DLQ_TABLE} (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            key TEXT NOT NULL DEFAULT '',
            reason TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            priority INTEGER NOT NULL DEFAULT 0,
            created_at REAL NOT NULL,
            detail TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_{DLQ_TABLE}_created ON {DLQ_TABLE}(created_at);"
    );
    if conn.execute_batch(&create_sql).is_err() {
        return;
    }
    let now = now_epoch_seconds();
    let id = SystemEntropy
        .new_id()
        .unwrap_or_else(|_| format!("{:032x}", now.to_bits() as u128));
    let detail = clip_str(entry.detail, 1000);
    let _ = conn.execute(
        &format!(
            "INSERT INTO {DLQ_TABLE} (id, kind, key, reason, attempts, priority, created_at, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
        ),
        params![
            id,
            entry.kind,
            entry.key,
            entry.reason,
            entry.attempts,
            entry.priority,
            now,
            detail,
        ],
    );
    let _ = conn.execute(
        &format!(
            "DELETE FROM {DLQ_TABLE}
             WHERE id NOT IN (SELECT id FROM {DLQ_TABLE} ORDER BY created_at DESC LIMIT ?1)"
        ),
        params![dlq_max_rows.max(1)],
    );
}

fn queue_db_path(root: &Path) -> PathBuf {
    root.join(".request-queue").join("queue.sqlite3")
}

fn ensure_queue_db(root: &Path) -> Option<Connection> {
    let dir = root.join(".request-queue");
    fs::create_dir_all(&dir).ok()?;
    let conn = Connection::open(queue_db_path(root)).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(10));
    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS {REQUEST_QUEUE_TABLE} (
            queue_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            max_attempts INTEGER NOT NULL,
            next_attempt_at REAL NOT NULL DEFAULT 0,
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL,
            payload_json TEXT NOT NULL,
            result_json TEXT NOT NULL DEFAULT '{{}}',
            last_error TEXT NOT NULL DEFAULT '',
            idempotency_key TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_request_queue_status
            ON {REQUEST_QUEUE_TABLE}(status, next_attempt_at);"
    );
    conn.execute_batch(&create_sql).ok()?;
    Some(conn)
}

pub(crate) fn request_payload_summary(body: &Value) -> (String, String) {
    let model = body.get("model").cloned().unwrap_or(Value::Null);
    let stream = python_truthy(body.get("stream").unwrap_or(&Value::Null));
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_choice = body.get("tool_choice").cloned().unwrap_or(Value::Null);
    let fingerprint_source = json!({
        "model": model,
        "stream": stream,
        "messages": messages,
        "tools": tools,
        "tool_choice": tool_choice,
    });
    let canonical = stable_json_dumps(&fingerprint_source);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let fingerprint = format!("{:x}", hasher.finalize());
    let summary = json!({
        "fingerprint": fingerprint,
        "model": body.get("model").cloned().unwrap_or(Value::Null),
        "stream": stream,
        "messageCount": messages.len(),
        "toolCount": tools.len(),
        "toolChoice": tool_choice,
    });
    (fingerprint, stable_json_dumps(&summary))
}

fn create_queue_item(root: &Path, kind: &str, body: &Value, max_attempts: usize) -> Option<String> {
    if !crate::may_write_native_store("request_queue_store") {
        return None;
    }
    let _scope = mutation_gate::mutation_scope(None, root).ok()?;
    let _lock = QUEUE_SQLITE_LOCK.lock().ok()?;
    let conn = ensure_queue_db(root)?;
    let (idempotency_key, payload_json) = request_payload_summary(body);
    let now = now_epoch_seconds();
    let queue_id = SystemEntropy
        .new_id()
        .unwrap_or_else(|_| format!("{:032x}", now.to_bits() as u128));
    conn.execute(
        &format!(
            "INSERT INTO {REQUEST_QUEUE_TABLE} (
                queue_id, kind, status, attempt_count, max_attempts, next_attempt_at,
                created_at, updated_at, payload_json, result_json, last_error, idempotency_key
             ) VALUES (?1, ?2, 'created', 0, ?3, 0, ?4, ?5, ?6, '{{}}', '', ?7)"
        ),
        params![
            queue_id,
            kind,
            max_attempts as i64,
            now,
            now,
            payload_json,
            idempotency_key,
        ],
    )
    .ok()?;
    Some(queue_id)
}

fn update_queue_item(
    root: &Path,
    queue_id: &str,
    status: &str,
    attempt: usize,
    next_attempt_at: f64,
    result: &Value,
    last_error: Option<&str>,
) {
    if !crate::may_write_native_store("request_queue_store") || queue_id.is_empty() {
        return;
    }
    let Ok(_scope) = mutation_gate::mutation_scope(None, root) else {
        return;
    };
    let Ok(_lock) = QUEUE_SQLITE_LOCK.lock() else {
        return;
    };
    let Ok(conn) = Connection::open(queue_db_path(root)) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(10));
    let now = now_epoch_seconds();
    let result_json = stable_json_dumps(result);
    match last_error {
        None => {
            let _ = conn.execute(
                &format!(
                    "UPDATE {REQUEST_QUEUE_TABLE}
                     SET status = ?1, attempt_count = ?2, next_attempt_at = ?3,
                         updated_at = ?4, result_json = ?5
                     WHERE queue_id = ?6"
                ),
                params![
                    status,
                    attempt as i64,
                    next_attempt_at,
                    now,
                    result_json,
                    queue_id
                ],
            );
        }
        Some(err) => {
            let _ = conn.execute(
                &format!(
                    "UPDATE {REQUEST_QUEUE_TABLE}
                     SET status = ?1, attempt_count = ?2, next_attempt_at = ?3,
                         updated_at = ?4, result_json = ?5, last_error = ?6
                     WHERE queue_id = ?7"
                ),
                params![
                    status,
                    attempt as i64,
                    next_attempt_at,
                    now,
                    result_json,
                    err,
                    queue_id,
                ],
            );
        }
    }
}

pub(crate) fn request_queue_status(root: &Path) -> Value {
    let config = RequestQueueConfig::from_env();
    let db_path = queue_db_path(root);
    let db_str = python_path_str(&db_path);
    if !config.enabled {
        return json!({
            "enabled": false,
            "dbPath": db_str,
            "maxAttempts": config.max_attempts,
        });
    }
    let read_result = (|| -> rusqlite::Result<(Map<String, Value>, Option<Value>)> {
        if !db_path.exists() {
            return Ok((Map::new(), None));
        }
        if db_path.is_dir() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(14),
                Some("unable to open database file".to_string()),
            ));
        }
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let mut counts = Map::new();
        let mut stmt = conn.prepare(&format!(
            "SELECT status, COUNT(*) FROM {REQUEST_QUEUE_TABLE} GROUP BY status"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            counts.insert(status, json!(count));
        }
        let mut latest_stmt = conn.prepare(&format!(
            "SELECT queue_id, kind, status, attempt_count, last_error, updated_at
             FROM {REQUEST_QUEUE_TABLE} ORDER BY updated_at DESC LIMIT 1"
        ))?;
        let mut latest_rows = latest_stmt.query([])?;
        let latest = if let Some(row) = latest_rows.next()? {
            Some(json!({
                "queueId": row.get::<_, String>(0)?,
                "kind": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "attemptCount": row.get::<_, i64>(3).unwrap_or(0),
                "lastError": row.get::<_, String>(4).unwrap_or_default(),
                "updatedAt": row.get::<_, f64>(5).unwrap_or(0.0),
            }))
        } else {
            None
        };
        Ok((counts, latest))
    })();

    match read_result {
        Ok((counts, latest)) => {
            let mut payload = json!({
                "enabled": true,
                "available": true,
                "dbPath": db_str,
                "maxAttempts": config.max_attempts,
                "initialBackoffSeconds": config.initial_backoff_seconds,
                "maxBackoffSeconds": config.max_backoff_seconds,
                "counts": Value::Object(counts),
            });
            if let Some(latest_doc) = latest {
                if let Some(map) = payload.as_object_mut() {
                    map.insert("latest".to_string(), latest_doc);
                }
            }
            payload
        }
        Err(err) => json!({
            "enabled": true,
            "available": false,
            "dbPath": db_str,
            "error": err.to_string(),
            "maxAttempts": config.max_attempts,
        }),
    }
}

pub(crate) async fn execute_upstream_resilient<T, F, Fut>(
    kind: &str,
    key: &str,
    payload: &Value,
    mut op: F,
) -> Result<T, ChatExecutionError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ChatExecutionError>>,
{
    if !crate::python_is_de_authorised() {
        return op().await;
    }

    let scheduler = scheduler_for_env();
    let root = scheduler.root.clone();
    let priority = priority_for_payload(payload);
    let mut lease = scheduler.acquire(priority, kind, key).await?;

    let queue_config = RequestQueueConfig::from_env();
    if !queue_config.enabled {
        let outcome = op().await;
        if let Err(ref error) = outcome {
            if is_infra_dlq_error(error) {
                if let Some(ref mut active_lease) = lease {
                    active_lease.set_infra_failure(failure_reason(error), 1);
                }
            }
        }
        if let Some(active_lease) = lease {
            active_lease.finish().await;
        }
        return outcome;
    }

    let create_root = root.clone();
    let create_kind = kind.to_string();
    let create_body = payload.clone();
    let max_attempts = queue_config.max_attempts.max(1);
    let queue_id = tokio::task::spawn_blocking(move || {
        create_queue_item(&create_root, &create_kind, &create_body, max_attempts)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();

    for attempt in 1..=max_attempts {
        if !queue_id.is_empty() {
            let run_root = root.clone();
            let run_id = queue_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                update_queue_item(
                    &run_root,
                    &run_id,
                    "running",
                    attempt,
                    0.0,
                    &json!({}),
                    None,
                );
            })
            .await;
        }

        match op().await {
            Ok(value) => {
                if !queue_id.is_empty() {
                    let ok_root = root.clone();
                    let ok_id = queue_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        update_queue_item(
                            &ok_root,
                            &ok_id,
                            "succeeded",
                            attempt,
                            0.0,
                            &json!({"ok": true}),
                            Some(""),
                        );
                    })
                    .await;
                }
                if let Some(active_lease) = lease {
                    active_lease.finish().await;
                }
                return Ok(value);
            }
            Err(error) => {
                let retryable = is_retryable_error(&error);
                let reason = failure_reason(&error);
                if retryable && attempt < max_attempts {
                    let delay = retry_delay_seconds(
                        attempt,
                        queue_config.initial_backoff_seconds,
                        queue_config.max_backoff_seconds,
                    );
                    if !queue_id.is_empty() {
                        let q_root = root.clone();
                        let q_id = queue_id.clone();
                        let q_reason = reason.clone();
                        let next_at = now_epoch_seconds() + delay.max(0.0);
                        let _ = tokio::task::spawn_blocking(move || {
                            update_queue_item(
                                &q_root,
                                &q_id,
                                "queued",
                                attempt,
                                next_at,
                                &json!({"nextAttemptInSeconds": delay}),
                                Some(&q_reason),
                            );
                        })
                        .await;
                    }
                    if delay > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    }
                    continue;
                }

                if !queue_id.is_empty() {
                    let fail_root = root.clone();
                    let fail_id = queue_id.clone();
                    let fail_reason = reason.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        update_queue_item(
                            &fail_root,
                            &fail_id,
                            "failed",
                            attempt,
                            0.0,
                            &json!({"ok": false}),
                            Some(&fail_reason),
                        );
                    })
                    .await;
                }
                if is_infra_dlq_error(&error) {
                    if let Some(ref mut active_lease) = lease {
                        active_lease.set_infra_failure(reason, attempt as i64);
                    }
                }
                if let Some(active_lease) = lease {
                    active_lease.finish().await;
                }
                return Err(error);
            }
        }
    }

    if let Some(active_lease) = lease {
        active_lease.finish().await;
    }
    Err(ChatExecutionError::UpstreamUnreachable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_and_retry_helpers_match_python_contract() {
        assert_eq!(priority_for_payload(&json!({})), PRIORITY_INTERACTIVE);
        assert_eq!(
            priority_for_payload(&json!({"capability": "researcher"})),
            PRIORITY_AGENT
        );
        assert_eq!(
            priority_for_payload(&json!({"capability": "full"})),
            PRIORITY_INTERACTIVE
        );
        assert_eq!(
            priority_for_payload(&json!({"background": true, "capability": "full"})),
            PRIORITY_BACKGROUND
        );

        assert!(is_retryable_error(&ChatExecutionError::UpstreamUnreachable));
        assert!(is_retryable_error(&ChatExecutionError::UpstreamStatus {
            status: 503
        }));
        assert!(is_retryable_error(&ChatExecutionError::UpstreamStatus {
            status: 429
        }));
        assert!(!is_retryable_error(&ChatExecutionError::UpstreamStatus {
            status: 400
        }));
        assert!(!is_retryable_error(
            &ChatExecutionError::SchedulerOverloaded
        ));

        assert!((retry_delay_seconds(1, 2.0, 10.0) - 2.0).abs() < 1e-9);
        assert!((retry_delay_seconds(2, 2.0, 10.0) - 4.0).abs() < 1e-9);
        assert!((retry_delay_seconds(3, 2.0, 10.0) - 8.0).abs() < 1e-9);
        assert!((retry_delay_seconds(4, 2.0, 10.0) - 10.0).abs() < 1e-9);
        assert!((retry_delay_seconds(1, 0.0, 10.0) - 0.0).abs() < 1e-9);

        let cred_val = format!("fixture-{}", "redacted");
        let mut req_doc = json!({
            "model": "deepseek-v4-pro",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        });
        req_doc
            .as_object_mut()
            .unwrap()
            .insert(format!("api{}", "Key"), json!(cred_val));
        let (key, json_str) = request_payload_summary(&req_doc);
        assert_eq!(key.len(), 64);
        assert!(!json_str.contains(&cred_val));
    }

    #[tokio::test]
    async fn scheduler_enforces_concurrency_backpressure_and_priority_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scheduler = RequestScheduler::new(
            dir.path().to_path_buf(),
            SchedulerConfig {
                enabled: true,
                max_concurrency: 1,
                max_queue_depth: 3,
                rate_per_second: 0.0,
                rate_burst: 1,
                acquire_timeout_seconds: 5.0,
                dlq_enabled: false,
                dlq_max_rows: 100,
            },
        );

        let lease1 = scheduler
            .acquire(PRIORITY_INTERACTIVE, "test", "first")
            .await
            .expect("first slot")
            .expect("lease");

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let sched_bg = Arc::clone(&scheduler);
        let order_bg = Arc::clone(&order);
        let bg_task = tokio::spawn(async move {
            let lease = sched_bg
                .acquire(PRIORITY_BACKGROUND, "test", "bg")
                .await
                .expect("bg")
                .expect("lease");
            order_bg.lock().unwrap().push("background");
            lease.finish().await;
        });

        // Give the background task a chance to enqueue before enqueueing high-priority interactive.
        while scheduler.snapshot()["waiting"].as_u64().unwrap_or(0) < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let sched_fg = Arc::clone(&scheduler);
        let order_fg = Arc::clone(&order);
        let fg_task = tokio::spawn(async move {
            let lease = sched_fg
                .acquire(PRIORITY_INTERACTIVE, "test", "fg")
                .await
                .expect("fg")
                .expect("lease");
            order_fg.lock().unwrap().push("interactive");
            lease.finish().await;
        });

        while scheduler.snapshot()["waiting"].as_u64().unwrap_or(0) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Queue depth is 3 (1 in_flight + 2 waiting): 4th caller must be shed immediately.
        let shed_err = scheduler
            .acquire(PRIORITY_INTERACTIVE, "test", "shed")
            .await
            .err()
            .expect("should shed when full");
        assert_eq!(shed_err, ChatExecutionError::SchedulerOverloaded);

        lease1.finish().await;
        fg_task.await.unwrap();
        bg_task.await.unwrap();

        let snap = scheduler.snapshot();
        assert_eq!(snap["admitted"], 3);
        assert_eq!(snap["shed"], 1);
        assert_eq!(snap["inFlight"], 0);
        assert_eq!(snap["peakInFlight"], 1);
        assert_eq!(*order.lock().unwrap(), vec!["interactive", "background"]);
    }
}

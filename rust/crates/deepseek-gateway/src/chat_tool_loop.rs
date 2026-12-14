//! The non-streaming tool round loop — the core of `call_deepseek`'s tool loop.
//!
//! This is the wiring slice: it gives `deepseek_policy::tool_dispatch::dispatch`
//! its first production caller. One round here is exactly the oracle's loop
//! body, in the oracle's order:
//!
//! ```text
//! for tool_round in range(max_tool_rounds + 2):
//!     turn = upstream(body)                     // exchange_turn
//!     usage_totals = merge_usage_totals(...)     // chat_execution
//!     tool_calls = normalize(answer.tool_calls)  // the lenient round layer
//!     if not tool_calls: break                   // decide_round::Finish
//!     if tool_round >= max: force_final(body)    // decide_round::ForceFinalAnswer
//!     else: body = append_tool_exchange(body,    // decide_round::Continue
//!               answer, tool_calls, execute_tool_calls(tool_calls))
//! ```
//!
//! # What runs and what does not
//!
//! All eighteen dispatch branches execute for real here. `browser_*` runs the
//! safety gate and the static HTML controller (the same fallback the oracle
//! uses when Playwright is absent). Playwright itself is not ported; Media/RAG
//! snapshot writes stay Python-owned. Private hosts and high-risk clicks are
//! refused by policy rather than answering `Tool did not run`.
//!
//! # What is deliberately not ported from the surrounding oracle loop
//!
//! Each of these is a real gap with an owner, not a silent drop:
//! - the **web-search provider** — no callback is injected, so `web_search` /
//!   `compare_search_results` answer "not enabled for this request";
//! - **external `mcp__*` bridging** — native `/mcp` runs local tools; a bridged
//!   name is a tool error, not a silent success;
//! - the **artifact terminal check** (`terminal_artifact_result_from_messages`)
//!   and `ensure_pptx_response` remain out of the loop even though the three
//!   generators now run;
//! - semantic cache, memory retrieval between rounds, scheduler leases,
//!   resiliency retries, traces/spans, the budget ledger, `system_note`
//!   emission, and the cancel event (a dropped client connection stops the
//!   loop the same way it stops any handler: the future stops being polled).
//!
//! # Divergences kept on purpose
//!
//! - the workspace root comes from `DEEPSEEK_INFRA_ROOT` (unset ⇒ no workspace,
//!   so data branches answer "not enabled for this request"); the oracle reads
//!   `config.ROOT`, a module global, so it always has one;
//! - the policy profile is the oracle's main-chat default (`capability: full`,
//!   schema/confirm knobs off, sanitization on, secrets = the process's
//!   `DEEPSEEK_API_KEY` + `AUTH_TOKEN`); payload-driven narrowing
//!   (`capability` / `allowedTools` / `approvedTools`) and the context-taint
//!   firewall are not ported, and the OpenAI facade carries no fields for them;
//! - concurrency is not reproduced: `execute_tool_calls` runs its parallel
//!   group sequentially, which yields the same index-ordered list.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::chat_execution::{
    ChatCompletionResult, ChatExecutionError, UpstreamConfig, UpstreamTurn, exchange_turn,
    final_answer, merge_usage_totals,
};
use crate::fetch_provider::{locked_http_get, timeout_from_env};
use crate::search_provider::SearchProvider;
use crate::tool_rounds::{self, RoundDecision};
use deepseek_policy::core_utils::SystemClock;
use deepseek_policy::entropy::SystemEntropy;
use deepseek_policy::fetch_url::{self, FetchContext};
use deepseek_policy::file_cache::FileCache;
use deepseek_policy::tool_batch::{self, execute_tool_calls};
use deepseek_policy::tool_dispatch::{
    self, MAX_TOOL_CALLS_PER_RESPONSE, WorkspaceContext, dispatch,
};
use deepseek_policy::tool_policy::{ToolPolicy, ToolPolicyConfig};
use deepseek_policy::tool_search::ExecutorContext;

/// The workspace dependencies the data branches run against, bundled so one
/// request can hold them and the file cache persists across that request's
/// calls (and rounds).
///
/// The oracle's equivalents are module globals in `infra.data.*`; the root is
/// the one piece this process cannot derive, so it comes from the environment.
pub struct WorkspaceBundle {
    root: PathBuf,
    file_cache: FileCache,
    entropy: SystemEntropy,
    clock: SystemClock,
}

impl WorkspaceBundle {
    /// The workspace root. The search cache lives under it (`<root>/.search-cache`),
    /// which is why the search provider needs this rather than a path of its own.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            file_cache: FileCache::new(),
            entropy: SystemEntropy,
            clock: SystemClock,
        }
    }

    /// The borrow-view the data branches take. `vector_hits` is `None` — the
    /// `local_rag` index is not ported, which reproduces the oracle's own
    /// `except Exception` degradation path — and `on_memory_suggestion` is
    /// `None`, so a suggestion is still built and returned, just not notified:
    /// the OpenAI envelope has no `memorySuggestions` channel to carry it.
    fn view(&self) -> WorkspaceContext<'_> {
        self.view_with(None)
    }

    /// The same view with the `memory_suggestion_callback` wired.
    ///
    /// `/api/chat` is the one route with a `memorySuggestions` channel — the NDJSON
    /// `done` event and the `memory_suggestion` event both carry it — so it supplies a
    /// callback here and the OpenAI facade does not. `None` is not "no suggestion": the
    /// branch still builds one and returns it in the tool result; only the notification
    /// is absent.
    fn view_with<'a>(
        &'a self,
        on_memory_suggestion: Option<&'a (dyn Fn(&Value) + Send + Sync)>,
    ) -> WorkspaceContext<'a> {
        WorkspaceContext {
            root: &self.root,
            entropy: &self.entropy,
            clock: &self.clock,
            file_cache: &self.file_cache,
            search_files: crate::native_rag::search_files,
            vector_hits: None,
            on_memory_suggestion,
            default_memory_scope: "global",
        }
    }
}

/// Per-request tool execution: what `dispatch` needs for this request's calls.
///
/// Constructed per request (the file cache is request-scoped by contract), from
/// the server environment. The policy is shared across the request's rounds and
/// calls — its counters accumulate exactly as the oracle's single `tool_policy`
/// object does across its loop.
#[derive(Clone)]
pub struct ToolRoundExecutor {
    workspace: Option<Arc<WorkspaceBundle>>,
    policy: Option<Arc<Mutex<ToolPolicy>>>,
    search_provider: Option<SearchProvider>,
    /// The browser engine, when this deployment has one. `None` is the documented
    /// static-controller fallback, not a failure: `browser_*` still runs the safety
    /// gate and the session registry, and only the controller changes.
    browser_engine: Option<Arc<dyn deepseek_policy::browser_engine::BrowserEngine>>,
}

pub type SuggestionCallback = Arc<dyn Fn(&Value) + Send + Sync>;

impl ToolRoundExecutor {
    /// A role's grant is enforced even when the ordinary global policy is off.
    /// Search state is shared across retries and revision, so the researcher's
    /// retained 15-search allowance is never renewed by restarting a worker.
    pub(crate) fn for_agent(&self, role: &str) -> Self {
        let config = ToolPolicyConfig {
            capability: role.into(),
            allowed_tools: Some(
                deepseek_policy::tool_policy::capability_tools(role)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
            enabled: true,
            secrets: ["DEEPSEEK_API_KEY", "AUTH_TOKEN"]
                .into_iter()
                .filter_map(|key| std::env::var(key).ok())
                .filter(|value| !value.is_empty())
                .collect(),
            ..ToolPolicyConfig::default()
        };
        Self {
            workspace: self.workspace.clone(),
            policy: Some(Arc::new(Mutex::new(ToolPolicy::new(config)))),
            search_provider: self.search_provider.as_ref().map(SearchProvider::for_agent),
            browser_engine: self.browser_engine.clone(),
        }
    }

    /// Shared provider state for prefetch and the request's subsequent tool rounds.
    pub fn search_provider(&self) -> Option<SearchProvider> {
        self.search_provider.clone()
    }

    /// Build one from injected parts. `None` workspace/policy are the honest
    /// states: data branches then report "not enabled for this request" and
    /// calls run ungated, both mirroring the oracle's disabled paths.
    pub fn new(workspace: Option<WorkspaceBundle>, policy: Option<ToolPolicy>) -> Self {
        Self::with_browser_engine(workspace, policy, None)
    }

    /// Build one with an engine behind the `browser_*` family.
    pub fn with_browser_engine(
        workspace: Option<WorkspaceBundle>,
        policy: Option<ToolPolicy>,
        browser_engine: Option<Arc<dyn deepseek_policy::browser_engine::BrowserEngine>>,
    ) -> Self {
        let search_provider = workspace
            .as_ref()
            .map(|bundle| SearchProvider::from_env(bundle.root().to_path_buf()));
        Self {
            workspace: workspace.map(Arc::new),
            policy: policy.map(|policy| Arc::new(Mutex::new(policy))),
            search_provider,
            browser_engine,
        }
    }

    /// The agent worker's root, with the same policy and search provider the
    /// chat loop builds. The browser engine stays unset here; `from_env` is the
    /// path that probes one.
    pub fn for_workspace(root: PathBuf) -> Self {
        Self::with_browser_engine(Some(WorkspaceBundle::new(root)), policy_from_env(), None)
    }

    /// From the server environment, mirroring the oracle's defaults.
    ///
    /// The engine is built from `DEEPSEEK_BROWSER_ENGINE_ADDR` (or the sidecar's
    /// default loopback address) and probed once: an address that does not answer
    /// leaves `browser_*` on the static controller, which is what the oracle does
    /// when `playwright` is not importable.
    pub fn from_env() -> Self {
        let workspace = std::env::var_os("DEEPSEEK_INFRA_ROOT")
            .map(PathBuf::from)
            .map(WorkspaceBundle::new);
        Self::with_browser_engine(
            workspace,
            policy_from_env(),
            crate::browser_engine_client::browser_engine_from_env(),
        )
    }

    /// The workspace, fetch, search callback, and browser engine `dispatch` uses.
    ///
    /// `execute_call_sync` and the agent continuation both enter through here, so
    /// a retained data-plane tool sees the same root as a chat tool call.
    pub fn with_chat_execution_context<T>(
        &self,
        on_memory_suggestion: Option<&(dyn Fn(&Value) + Send + Sync)>,
        body: impl FnOnce(&ExecutorContext<'_>) -> T,
    ) -> T {
        bind_chat_execution_context(
            self.workspace.as_deref(),
            self.search_provider.clone(),
            self.browser_engine(),
            on_memory_suggestion,
            body,
        )
    }

    fn browser_engine(&self) -> Option<&dyn deepseek_policy::browser_engine::BrowserEngine> {
        self.browser_engine.as_deref()
    }

    /// Run one tool the way MCP `tools/call` does: policy-gated `dispatch`,
    /// returning the envelope (success, denial, or unsupported).
    pub fn execute_call_sync(&self, name: &str, arguments: &Value) -> Value {
        self.with_chat_execution_context(None, |context| {
            let mut policy_guard = self.policy.as_ref().map(|shared| {
                shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            match dispatch(name, arguments, policy_guard.as_deref_mut(), None, context) {
                tool_dispatch::DispatchOutcome::Executed(value)
                | tool_dispatch::DispatchOutcome::Denied(value)
                | tool_dispatch::DispatchOutcome::Unsupported(value) => value,
                tool_dispatch::DispatchOutcome::Unported { tool, .. } => {
                    tool_batch::did_not_run_output(&json!({"function": {"name": tool}}))
                }
            }
        })
    }

    /// Execute the finalized calls of one round and assemble the
    /// `role: "tool"` messages, mirroring the keyword arguments threaded
    /// through the oracle's `execute_tool_calls`.
    ///
    /// Runs on the blocking pool: the data branches take OS file locks (the
    /// mutation gate retries once a second for up to ten) and read stores, none
    /// of which belongs on the async runtime.
    pub async fn run_round(&self, tool_calls: Vec<Value>) -> Vec<Value> {
        self.run_round_with_suggestions(tool_calls, None).await
    }

    /// The same round with the `memory_suggestion_callback` wired.
    ///
    /// `/api/chat` is the one route whose protocol carries `memorySuggestions` — both
    /// as its own `memory_suggestion` event and inside the terminal `done` event — so
    /// it passes a callback here. The OpenAI facade passes `None`, which is not "no
    /// suggestion": the branch still builds one and returns it in the tool result.
    ///
    /// The callback is `'static` because the round runs under `spawn_blocking`, whose
    /// task cannot borrow from the caller. A caller that needs per-request state closes
    /// over an `Arc`.
    pub async fn run_round_with_suggestions(
        &self,
        tool_calls: Vec<Value>,
        on_memory_suggestion: Option<SuggestionCallback>,
    ) -> Vec<Value> {
        let selected: Vec<Value> = tool_calls
            .iter()
            .take(MAX_TOOL_CALLS_PER_RESPONSE)
            .cloned()
            .collect();
        let has_bridged = selected.iter().any(|call| {
            let name = tool_dispatch::tool_call_name(call);
            name.starts_with("mcp__") || name.starts_with("a2a__")
        });
        if !has_bridged {
            return self
                .run_local_calls_blocking(selected, on_memory_suggestion)
                .await;
        }
        let mut results = Vec::with_capacity(selected.len());
        let root = self.workspace.as_deref().map(WorkspaceBundle::root);
        for call in selected {
            let name = tool_dispatch::tool_call_name(&call);
            if name.starts_with("mcp__") || name.starts_with("a2a__") {
                if let Some(denied) = crate::retained_store_denial(&name) {
                    results.push(tool_batch::tool_result_message(&call, &denied));
                    continue;
                }
                let raw_args = call
                    .get("function")
                    .and_then(|function| function.get("arguments"))
                    .cloned();
                let args = Value::Object(tool_dispatch::parse_tool_arguments(raw_args.as_ref()));
                let output = if name.starts_with("mcp__") {
                    crate::external_mcp_routes::execute_bridged_tool(
                        &name,
                        &args,
                        self.policy.as_deref(),
                        root,
                    )
                    .await
                } else {
                    crate::a2a_client::execute_bridged_peer_tool(
                        &name,
                        &args,
                        self.policy.as_deref(),
                        root,
                    )
                    .await
                };
                results.push(tool_batch::tool_result_message(&call, &output));
            } else {
                let single = self
                    .run_local_calls_blocking(vec![call], on_memory_suggestion.clone())
                    .await;
                results.extend(single);
            }
        }
        results
    }

    async fn run_local_calls_blocking(
        &self,
        selected: Vec<Value>,
        on_memory_suggestion: Option<SuggestionCallback>,
    ) -> Vec<Value> {
        let workspace = self.workspace.clone();
        let policy = self.policy.clone();
        let engine = self.browser_engine.clone();
        let search_provider = self.search_provider.clone();
        let fallback = selected.clone();
        let joined = tokio::task::spawn_blocking(move || {
            // The web-search provider is per request, like the executor: its memo and
            // turn counter are the oracle's closure variables, so one callback must
            // live across every round of this request.
            //
            // It is built whenever a workspace exists, **not** only when a key is set:
            // the oracle calls `perform_web_search` regardless and lets
            // `search_tavily` raise the missing-key error, so an unconfigured
            // deployment gets a precise "not configured" failure rather than the
            // executor's generic "not enabled for this request".
            bind_chat_execution_context(
                workspace.as_deref(),
                search_provider,
                engine.as_deref(),
                on_memory_suggestion.as_deref(),
                |context| {
                    execute_tool_calls(&selected, &|| false, &|call| {
                        let name = tool_dispatch::tool_call_name(call);
                        // The memory store has exactly one authoritative writer. While Python owns
                        // it, this loop must not delete from it. The same gate covers reminders:
                        // both sides use `reminders.json` -> `reminders.tmp`, so two writers can
                        // interleave. `suggest_memory` writes nothing and stays open.
                        if let Some(denied) = crate::retained_store_denial(&name) {
                            return tool_dispatch::DispatchOutcome::Denied(denied);
                        }
                        let arguments = call
                            .get("function")
                            .and_then(|function| function.get("arguments"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let mut policy_guard = policy.as_ref().map(|shared| {
                            shared
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        });
                        dispatch(
                            &name,
                            &arguments,
                            policy_guard.as_deref_mut(),
                            // `schema_for_tool` — the schema catalog — is not ported;
                            // with `enforce_schema` off (the oracle default) the
                            // absence changes no verdict.
                            None,
                            context,
                        )
                    })
                },
            )
        })
        .await;
        match joined {
            Ok(results) => results,
            // The blocking task died (a panic inside a branch). Resolve every
            // selected slot through the batch layer's own "did not run"
            // envelope rather than inventing results — the same resolution its
            // None-slot path applies.
            Err(_) => fallback
                .iter()
                .map(|call| {
                    tool_batch::tool_result_message(call, &tool_batch::did_not_run_output(call))
                })
                .collect(),
        }
    }
}

/// One construction of the chat tool context. Callers pass the closure that
/// runs `dispatch`; they do not assemble a second workspace or fetch stack.
fn bind_chat_execution_context<T>(
    workspace: Option<&WorkspaceBundle>,
    search: Option<SearchProvider>,
    browser_engine: Option<&dyn deepseek_policy::browser_engine::BrowserEngine>,
    on_memory_suggestion: Option<&(dyn Fn(&Value) + Send + Sync)>,
    body: impl FnOnce(&ExecutorContext<'_>) -> T,
) -> T {
    let view = workspace.map(|bundle| match on_memory_suggestion {
        Some(callback) => bundle.view_with(Some(callback)),
        None => bundle.view(),
    });
    let callback = search.map(SearchProvider::callback);
    let timeout_seconds = timeout_from_env();
    let now_epoch = fetch_url::system_now();
    let dns = fetch_url::system_dns;
    let http = locked_http_get;
    let fetch = workspace.map(|bundle| FetchContext {
        root: bundle.root(),
        now_epoch,
        timeout_seconds,
        dns: &dns,
        http: &http,
    });
    let context = ExecutorContext {
        web_search: callback
            .as_ref()
            .map(|callback| callback as &deepseek_policy::tool_search::WebSearchCallback),
        workspace: view.as_ref(),
        fetch: fetch.as_ref(),
        browser_engine,
    };
    body(&context)
}

/// The oracle's `build_tool_policy` for the main-chat shape this facade serves:
/// enabled by default, `capability: full`, the four strictness knobs at the
/// `ToolPolicySettings` defaults, and the process's own credentials as the
/// secret-exfiltration blocklist (`settings.deepseek_api_key`,
/// `settings.auth.token` there).
fn policy_from_env() -> Option<ToolPolicy> {
    // `_env_bool` semantics: unset/blank keeps the default, anything else is
    // truthy only in the oracle's four spellings.
    let enabled = match std::env::var("TOOL_POLICY_ENABLED") {
        Ok(raw) if !raw.trim().is_empty() => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => true,
    };
    if !enabled {
        return None;
    }
    let config = ToolPolicyConfig {
        secrets: ["DEEPSEEK_API_KEY", "AUTH_TOKEN"]
            .into_iter()
            .filter_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .collect(),
        ..ToolPolicyConfig::default()
    };
    Some(ToolPolicy::new(config))
}

/// Run the non-streaming chat tool loop and return the final answer.
///
/// `prepared` is the output of `request_preparation::prepare_chat_request`; the
/// loop's working body starts there and is rebuilt by
/// [`tool_rounds::append_tool_exchange`] / `force_final_answer_without_tools`.
pub async fn execute_chat_with_tool_rounds(
    config: &UpstreamConfig,
    prepared: &Value,
    executor: &ToolRoundExecutor,
) -> Result<ChatCompletionResult, ChatExecutionError> {
    let completed = execute_chat_turn(config, prepared, executor).await?;
    final_answer(&completed.turn, &completed.usage)
}

/// The product JSON route retains reasoning, raw accumulated usage and tool
/// suggestions, which the OpenAI envelope does not expose.
pub(crate) struct CompletedToolTurn {
    pub turn: UpstreamTurn,
    pub usage: Value,
    pub tool_call_count: usize,
    pub tool_names: Vec<String>,
    pub memory_suggestions: Vec<Value>,
}

pub(crate) async fn execute_chat_turn(
    config: &UpstreamConfig,
    prepared: &Value,
    executor: &ToolRoundExecutor,
) -> Result<CompletedToolTurn, ChatExecutionError> {
    execute_chat_turn_with_limit(config, prepared, executor, tool_rounds::MAX_TOOL_ROUNDS).await
}

/// A zero limit forces an unexpected tool-call turn to a final answer without
/// executing any calls, retaining the judge's `max_tool_rounds=0` behavior.
pub(crate) async fn execute_chat_turn_with_limit(
    config: &UpstreamConfig,
    prepared: &Value,
    executor: &ToolRoundExecutor,
    max_tool_rounds: usize,
) -> Result<CompletedToolTurn, ChatExecutionError> {
    let mut body = prepared.clone();
    let mut usage_totals = Value::Object(serde_json::Map::new());
    let mut last_turn: Option<UpstreamTurn> = None;
    let mut tool_call_count = 0;
    let mut tool_names = Vec::new();
    let suggestions: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let on_suggestion: SuggestionCallback = Arc::new({
        let suggestions = suggestions.clone();
        move |suggestion| {
            suggestions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(suggestion.clone());
        }
    });
    for tool_round in 0..(max_tool_rounds + 2) {
        let turn = exchange_turn(config, &body).await?;
        usage_totals = merge_usage_totals(&usage_totals, &turn.usage);
        let calls = turn.tool_calls();
        let content = turn.content();
        let reasoning = turn.reasoning_content();
        let decision = tool_rounds::decide_round(calls.len(), tool_round, max_tool_rounds);
        last_turn = Some(turn);
        match decision {
            RoundDecision::Finish => break,
            RoundDecision::ForceFinalAnswer => {
                tool_names.extend(tool_rounds::tool_names(&calls));
                body = tool_rounds::force_final_answer_without_tools(&body);
            }
            RoundDecision::Continue => {
                tool_call_count += calls.len();
                tool_names.extend(tool_rounds::tool_names(&calls));
                let results = executor
                    .run_round_with_suggestions(calls.clone(), Some(on_suggestion.clone()))
                    .await;
                body = tool_rounds::append_tool_exchange(
                    &body, &content, &reasoning, &calls, &results,
                );
            }
        }
    }
    let turn = last_turn.ok_or(ChatExecutionError::NoAnswer)?;
    let memory_suggestions = suggestions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    Ok(CompletedToolTurn {
        turn,
        usage: usage_totals,
        tool_call_count,
        tool_names,
        memory_suggestions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: &str) -> Value {
        json!({"id": "call-1", "type": "function", "function": {"name": name, "arguments": arguments}})
    }

    #[tokio::test]
    async fn a_data_branch_runs_against_the_injected_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        // The proof of injection has to come from a **read** now: `create_reminder` is refused while
        // the reminders store is undeclared (it is still Python's), so the write that used to carry
        // this evidence is gone. Seeding the store under the injected root and finding it is the
        // stronger check anyway — a branch reading any other root would come back empty.
        let reminders_dir = root.join(".reminders");
        std::fs::create_dir_all(&reminders_dir).unwrap();
        std::fs::write(
            reminders_dir.join("reminders.json"),
            serde_json::to_string(&json!([{
                "id": "r-seeded",
                "title": "buy milk",
                "content": "two litres",
                "dueAt": "2027-01-01T09:00:00Z",
                "createdAt": 1_800_000_000_000u64,
                "notified": false,
            }]))
            .unwrap(),
        )
        .unwrap();

        let executor = ToolRoundExecutor::new(Some(WorkspaceBundle::new(root.clone())), None);
        let results = executor.run_round(vec![call("list_reminders", "{}")]).await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["role"], "tool");
        assert_eq!(results[0]["tool_call_id"], "call-1");
        let content = results[0]["content"].as_str().unwrap();
        assert!(content.contains("\"ok\":true"), "content: {content}");
        assert!(content.contains("\"tool\":\"list_reminders\""));
        assert!(
            content.contains("buy milk"),
            "the branch did not read the injected root: {content}"
        );
    }

    #[tokio::test]
    async fn a_data_branch_without_a_workspace_reports_not_enabled() {
        let executor = ToolRoundExecutor::new(None, None);
        let results = executor.run_round(vec![call("list_reminders", "{}")]).await;
        let content = results[0]["content"].as_str().unwrap();
        assert!(content.contains("\"ok\":false"), "content: {content}");
        assert!(
            content.contains("no workspace context"),
            "content: {content}"
        );
        // The name is still attached so the model can tell which tool failed.
        assert!(content.contains("\"tool\":\"list_reminders\""));
    }

    #[tokio::test]
    async fn the_gate_runs_before_the_branch_when_a_policy_is_attached() {
        // An unregistered name is denied by the policy before routing; without
        // one it would reach the "Unsupported tool:" envelope instead.
        let executor = ToolRoundExecutor::new(None, Some(ToolPolicy::permissive()));
        let results = executor
            .run_round(vec![call("mcp__external__nope", "{}")])
            .await;
        let content = results[0]["content"].as_str().unwrap();
        assert!(content.contains("\"ok\":false"), "content: {content}");
        assert!(
            content.contains("blocked by tool policy"),
            "content: {content}"
        );
    }

    #[test]
    fn the_policy_profile_is_the_main_chat_default() {
        // ToolPolicyConfig::default() carries the ToolPolicySettings defaults
        // (enabled, no schema enforcement, no forced confirmation,
        // sanitization on) — the profile build_tool_policy produces for a
        // main-chat request. The unit here guards against the bundle drifting
        // into a different shape by accident.
        let policy = ToolPolicy::new(ToolPolicyConfig::default());
        assert_eq!(policy.capability(), "full");
    }

    #[test]
    fn the_unported_resolution_matches_the_batch_layer() {
        // The JoinError fallback resolves to the same envelope the batch layer
        // uses for a slot that produced nothing.
        let call = call("fetch_url", "{}");
        let message =
            tool_batch::tool_result_message(&call, &tool_batch::did_not_run_output(&call));
        let content = message["content"].as_str().unwrap();
        assert!(content.contains("Tool did not run"));
    }
}

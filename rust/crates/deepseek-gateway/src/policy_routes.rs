use std::path::{Path, PathBuf};

use axum::{Json, Router, extract::Query, routing::post};
use deepseek_core::TraceId;
use deepseek_policy::PolicyDecision;
use deepseek_policy::audit::{redact_path_target, redact_url_target};
use deepseek_policy::budget_ledger::{LedgerDeps, budget_status};
use deepseek_policy::budget_manager::today;
use deepseek_policy::budget_store::BudgetStore;
use deepseek_policy::capability::{Capability, RiskLevel, is_capability_allowed};
use deepseek_policy::context_manager::ContextManagerSettings;
use deepseek_policy::context_taint::{self, ContextTaintSettings};
use deepseek_policy::core_utils::utc_now_iso;
use deepseek_policy::path_guard::{PathPolicy, validate_workspace_path};
use deepseek_policy::tool_policy::{
    ToolAuditPaths, ToolPolicySettings, read_recent_audit, tool_policy_status,
};
use deepseek_policy::url_guard::{UrlPolicy, validate_url_access};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub fn router() -> Router {
    Router::new()
        .route("/policy/url", post(policy_url))
        .route("/policy/path", post(policy_path))
        .route("/policy/capability", post(policy_capability))
}

#[derive(Debug, Default, Deserialize)]
pub struct ToolPolicyQuery {
    limit: Option<String>,
}

/// Python `GET /api/tool-policy`: status payload + recent audit tail.
pub async fn api_tool_policy(Query(query): Query<ToolPolicyQuery>) -> Json<Value> {
    let limit = query
        .limit
        .as_deref()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(50);
    let settings = ToolPolicySettings::from_env();
    let paths = match std::env::var_os("DEEPSEEK_INFRA_ROOT") {
        Some(root) => ToolAuditPaths::under(PathBuf::from(root)),
        None => ToolAuditPaths::under(Path::new(".")),
    };
    Json(json!({
        "ok": true,
        "toolPolicy": tool_policy_status(&settings, &paths.log),
        "audit": read_recent_audit(&paths.log, limit),
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct BudgetQuery {
    scope: Option<String>,
}

/// Python `GET /api/budget`: ledger status for one scope.
pub async fn api_budget(Query(query): Query<BudgetQuery>) -> Json<Value> {
    let scope = query.scope.as_deref().unwrap_or("").trim();
    let scope = if scope.is_empty() { "global" } else { scope };
    let root = match std::env::var_os("DEEPSEEK_INFRA_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from("."),
    };
    let store = BudgetStore::new(root.join(".budget"), root.join(".budget").join("budget.db"));
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let day = today(epoch);
    let now_iso = utc_now_iso(epoch);
    let read_spend_row = |scope: &str, day: &str| store.read_spend_row(scope, day);
    let write_spend_row = |row: &Value| store.write_spend_row(row);
    let deps = LedgerDeps {
        database_present: store.database_present(),
        database_path: store.database_path(),
        day,
        now_iso,
        read_spend_row: &read_spend_row,
        write_spend_row: &write_spend_row,
    };
    let budget = budget_status(
        scope,
        &json!({}),
        &crate::provider_gateway::budget_settings(),
        &deps,
        "",
    );
    Json(json!({"ok": true, "budget": budget}))
}

/// Python `GET /api/rag/status`: read-only local RAG index snapshot.
pub async fn api_rag_status() -> Json<Value> {
    let root = match std::env::var_os("DEEPSEEK_INFRA_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from("."),
    };
    Json(json!({"ok": true, "localRag": crate::native_rag::status(&root)}))
}

/// Python `GET /api/taint`: the context-taint status block.
///
/// The block is the one `/api/config` embeds under `contextTaint`, and the ported
/// `taint_status` is already byte-identical to the oracle's (`context_taint` is a
/// complete port), so this route only had to be registered.
pub async fn api_taint() -> Json<Value> {
    Json(json!({
        "ok": true,
        "contextTaint": context_taint::taint_status(&ContextTaintSettings::from_env()),
    }))
}

/// Python `GET /api/gateway/status`: context-manager settings plus native or unported status.
pub async fn api_gateway_status() -> Json<Value> {
    let settings = ContextManagerSettings::from_env();
    let (request_queue, scheduler) = if crate::python_is_de_authorised() {
        let root = crate::scheduler_routes::runtime_root();
        tokio::task::spawn_blocking(move || {
            (
                crate::gateway_resiliency::request_queue_status(&root),
                crate::gateway_resiliency::scheduler_status(&root),
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                json!({"enabled": false, "available": false}),
                json!({"enabled": false}),
            )
        })
    } else {
        (
            json!({
                "enabled": false,
                "ported": false,
                "reason": "native request queue is not ported",
            }),
            json!({
                "ported": false,
                "reason": "python job scheduler is not ported",
            }),
        )
    };
    Json(json!({
        "ok": true,
        "gateway": {
            "contextManager": {
                "enabled": settings.enabled,
                "stableJson": settings.enabled,
                "toolOrder": "function.name",
                "slidingWindowMessages": settings.window_messages,
            },
            "requestQueue": request_queue,
            "scheduler": scheduler,
        }
    }))
}

async fn policy_url(Json(req): Json<Value>) -> Json<PolicyDecision> {
    let trace_id = parse_trace_id(&req);
    let Some(url) = required_string(&req, "url") else {
        return audited(
            PolicyDecision::invalid_request("url is required").with_trace_id(trace_id),
            None,
        );
    };
    let Some(capability) = optional_enum(&req, "capability", Capability::NetworkFetch) else {
        return audited(
            PolicyDecision::invalid_request("capability is invalid").with_trace_id(trace_id),
            redact_url_target(url),
        );
    };
    let Some(risk_level) = optional_enum(&req, "risk_level", RiskLevel::High) else {
        return audited(
            PolicyDecision::invalid_request("risk_level is invalid").with_trace_id(trace_id),
            redact_url_target(url),
        );
    };

    let decision = validate_url_access(url, &UrlPolicy::default())
        .with_context(capability, risk_level)
        .with_trace_id(trace_id);
    audited(decision, redact_url_target(url))
}

async fn policy_path(Json(req): Json<Value>) -> Json<PolicyDecision> {
    let trace_id = parse_trace_id(&req);
    let Some(root) = required_string(&req, "root") else {
        return audited(
            PolicyDecision::invalid_request("root is required").with_trace_id(trace_id),
            None,
        );
    };
    let Some(requested) = required_string(&req, "requested") else {
        return audited(
            PolicyDecision::invalid_request("requested path is required").with_trace_id(trace_id),
            None,
        );
    };
    let Some(capability) = optional_enum(&req, "capability", Capability::ReadFile) else {
        return audited(
            PolicyDecision::invalid_request("capability is invalid").with_trace_id(trace_id),
            redact_path_target(requested),
        );
    };
    let Some(risk_level) = optional_enum(&req, "risk_level", RiskLevel::High) else {
        return audited(
            PolicyDecision::invalid_request("risk_level is invalid").with_trace_id(trace_id),
            redact_path_target(requested),
        );
    };

    let decision = validate_workspace_path(Path::new(root), Path::new(requested), &PathPolicy)
        .with_context(capability, risk_level)
        .with_trace_id(trace_id);
    audited(decision, redact_path_target(requested))
}

async fn policy_capability(Json(req): Json<Value>) -> Json<PolicyDecision> {
    let trace_id = parse_trace_id(&req);
    let Some(requested) = required_enum::<Capability>(&req, "requested") else {
        return audited(
            PolicyDecision::invalid_request("requested capability is invalid")
                .with_trace_id(trace_id),
            None,
        );
    };
    let Some(max_risk) = required_enum::<RiskLevel>(&req, "max_risk") else {
        return audited(
            PolicyDecision::invalid_request("max_risk is invalid")
                .with_context(requested, RiskLevel::High)
                .with_trace_id(trace_id),
            None,
        );
    };
    let Some(granted_values) = req.get("granted").and_then(Value::as_array) else {
        return audited(
            PolicyDecision::invalid_request("granted capabilities must be an array")
                .with_context(requested, max_risk)
                .with_trace_id(trace_id),
            None,
        );
    };
    let granted: Option<Vec<Capability>> = granted_values.iter().map(parse_enum).collect();
    let Some(granted) = granted else {
        return audited(
            PolicyDecision::invalid_request("granted contains an invalid capability")
                .with_context(requested, max_risk)
                .with_trace_id(trace_id),
            None,
        );
    };

    let decision = is_capability_allowed(requested, &granted, max_risk).with_trace_id(trace_id);
    audited(decision, None)
}

fn audited(decision: PolicyDecision, target: Option<String>) -> Json<PolicyDecision> {
    // The request middleware emits bounded operational fields.  Do not log
    // policy targets, URLs, paths, tool names, reasons, or caller trace IDs.
    drop(target);
    Json(decision)
}

fn required_string<'a>(request: &'a Value, key: &str) -> Option<&'a str> {
    request
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn parse_trace_id(request: &Value) -> Option<TraceId> {
    required_string(request, "trace_id").map(|value| TraceId(value.to_string()))
}

fn required_enum<T: DeserializeOwned>(request: &Value, key: &str) -> Option<T> {
    request.get(key).and_then(parse_enum)
}

fn optional_enum<T: DeserializeOwned>(request: &Value, key: &str, default: T) -> Option<T> {
    match request.get(key) {
        Some(value) => parse_enum(value),
        None => Some(default),
    }
}

fn parse_enum<T: DeserializeOwned>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_trace_id_ignores_blank_values() {
        assert!(parse_trace_id(&serde_json::json!({"trace_id": "  "})).is_none());
    }

    #[test]
    fn invalid_enum_values_are_not_defaulted() {
        let request = serde_json::json!({"capability": "RootAccess"});
        let parsed = optional_enum(&request, "capability", Capability::ReadFile);
        assert!(parsed.is_none());
    }
}

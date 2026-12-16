//! Read-only Eval & Benchmark Comparison Dashboard HTTP routes.
//!
//! - `GET /api/eval/dashboard`
//!
//! Reads checked-in JSON reports under `<root>/evals/reports/` and baselines
//! under `<root>/evals/baselines/` without mutating disk or invoking Python.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use deepseek_policy::tool_policy::utc_isoformat_seconds;
use serde_json::{Value, json};

pub fn router() -> Router {
    Router::new().route("/api/eval/dashboard", get(api_eval_dashboard))
}

fn now_iso() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    utc_isoformat_seconds(seconds)
}

fn read_json_optional(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

type SemverKey = (u32, u32, u32, u8, u32);
type TrendBuckets = BTreeMap<&'static str, Vec<(SemverKey, Value)>>;

fn parse_semver_key(version: &str) -> SemverKey {
    let trimmed = version.trim().trim_start_matches('v');
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let (pre_rank, pre_num) = match pre {
        None => (1u8, 0u32),
        Some(tag) => {
            let num = tag
                .rsplit('.')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            (0u8, num)
        }
    };
    (major, minor, patch, pre_rank, pre_num)
}

fn extract_suite_score(report: &Value) -> Option<f64> {
    if let Some(score) = report.get("score").and_then(Value::as_f64) {
        return Some(score);
    }
    if let Some(rate) = report.get("passRate").and_then(Value::as_f64) {
        return Some(rate);
    }
    if let Some(summary) = report.get("summary").and_then(Value::as_object) {
        for key in [
            "passRate",
            "score",
            "overallScore",
            "successRate",
            "recallAt5",
        ] {
            if let Some(val) = summary.get(key).and_then(Value::as_f64) {
                return Some(val);
            }
        }
        let passed = summary.get("passed").and_then(Value::as_f64);
        let total = summary
            .get("total")
            .or_else(|| summary.get("cases"))
            .and_then(Value::as_f64);
        if let (Some(p), Some(t)) = (passed, total) {
            if t > 0.0 {
                return Some(((p / t) * 10_000.0).round() / 10_000.0);
            }
        }
    }
    None
}

fn collect_trend_series(reports_dir: &Path) -> Value {
    let prefixes = ["skills", "media", "browser", "automation"];
    let mut buckets: TrendBuckets = BTreeMap::new();
    for prefix in prefixes {
        buckets.insert(prefix, Vec::new());
    }

    if let Ok(entries) = std::fs::read_dir(reports_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".json") {
                continue;
            }
            for &prefix in &prefixes {
                let marker = format!("{prefix}-v");
                if let Some(rest) = name.strip_prefix(&marker) {
                    let version = rest.trim_end_matches(".json");
                    if let Some(doc) = read_json_optional(&path) {
                        let status = doc
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("UNKNOWN")
                            .to_string();
                        let score = extract_suite_score(&doc).unwrap_or(if status == "PASS" {
                            1.0
                        } else {
                            0.0
                        });
                        let generated_at = doc
                            .get("generatedAt")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if let Some(list) = buckets.get_mut(prefix) {
                            list.push((
                                parse_semver_key(version),
                                json!({
                                    "version": version,
                                    "status": status,
                                    "score": score,
                                    "generatedAt": generated_at,
                                    "file": name,
                                }),
                            ));
                        }
                    }
                }
            }
        }
    }

    let mut result = serde_json::Map::new();
    for (prefix, mut points) in buckets {
        points.sort_by_key(|(key, _)| *key);
        let tail: Vec<Value> = if points.len() > 16 {
            points.split_off(points.len() - 16)
        } else {
            points
        }
        .into_iter()
        .map(|(_, val)| val)
        .collect();
        result.insert(prefix.to_string(), Value::Array(tail));
    }
    Value::Object(result)
}

pub fn build_eval_dashboard(root: &Path) -> Value {
    let reports_dir = root.join("evals").join("reports");
    let latest = read_json_optional(&reports_dir.join("latest.json"));
    let baseline_compare = read_json_optional(&reports_dir.join("baseline-compare-latest.json"));
    let agent_latest = read_json_optional(&reports_dir.join("agent-latest.json"));
    let security_latest = read_json_optional(&reports_dir.join("security-latest.json"));
    let skill_latest = read_json_optional(&reports_dir.join("skill-latest.json"));
    let trends = collect_trend_series(&reports_dir);

    let mut available_reports: Vec<String> = std::fs::read_dir(&reports_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            name.ends_with(".json").then_some(name)
        })
        .collect();
    available_reports.sort();

    let statuses: Vec<&str> = [
        latest.as_ref(),
        baseline_compare.as_ref(),
        agent_latest.as_ref(),
        security_latest.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|doc| doc.get("status").and_then(Value::as_str))
    .collect();

    let overall_status = if statuses.is_empty() {
        "UNAVAILABLE"
    } else if statuses.iter().any(|s| *s == "FAIL") {
        "FAIL"
    } else if statuses.iter().any(|s| *s == "WARNING" || *s == "WARN") {
        "WARNING"
    } else {
        "PASS"
    };

    let rag_recall = latest
        .as_ref()
        .and_then(|d| d.pointer("/rag/recallAt5"))
        .and_then(Value::as_f64);
    let rag_mrr = latest
        .as_ref()
        .and_then(|d| d.pointer("/rag/mrr"))
        .and_then(Value::as_f64);
    let rag_p95_ms = latest
        .as_ref()
        .and_then(|d| d.pointer("/rag/latency/p95Ms"))
        .and_then(Value::as_f64);
    let tool_pass_rate = latest
        .as_ref()
        .and_then(|d| d.pointer("/toolPolicy/passRate"))
        .and_then(Value::as_f64);
    let injection_block_rate = security_latest
        .as_ref()
        .and_then(|d| {
            d.pointer("/summary/blockRate")
                .or_else(|| d.get("blockRate"))
        })
        .or_else(|| {
            latest
                .as_ref()
                .and_then(|d| d.pointer("/injection/blockRate"))
        })
        .and_then(Value::as_f64);
    let injection_bypass_rate = security_latest
        .as_ref()
        .and_then(|d| {
            d.pointer("/summary/bypassRate")
                .or_else(|| d.get("bypassRate"))
        })
        .or_else(|| {
            latest
                .as_ref()
                .and_then(|d| d.pointer("/injection/bypassRate"))
        })
        .and_then(Value::as_f64);
    let agent_success_rate = agent_latest
        .as_ref()
        .and_then(|d| {
            d.pointer("/summary/agentSuccessRate")
                .or_else(|| d.pointer("/metrics/agentSuccessRate"))
                .or_else(|| d.get("agentSuccessRate"))
        })
        .and_then(Value::as_f64);

    json!({
        "ok": true,
        "schemaVersion": "eval-dashboard-v1",
        "generatedAt": now_iso(),
        "overallStatus": overall_status,
        "summary": {
            "ragRecallAt5": rag_recall,
            "ragMrr": rag_mrr,
            "ragLatencyP95Ms": rag_p95_ms,
            "toolPolicyPassRate": tool_pass_rate,
            "injectionBlockRate": injection_block_rate,
            "injectionBypassRate": injection_bypass_rate,
            "agentSuccessRate": agent_success_rate,
            "reportCount": available_reports.len(),
        },
        "baselineCompare": baseline_compare,
        "suites": {
            "offline": latest,
            "agent": agent_latest,
            "security": security_latest,
            "skill": skill_latest,
        },
        "trends": trends,
        "availableReports": available_reports,
    })
}

async fn api_eval_dashboard() -> Response {
    let root = crate::data_routes::workspace_root();
    Json(build_eval_dashboard(&root)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_dashboard_from_eval_reports_and_sorts_semver_trends() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("evals").join("reports");
        std::fs::create_dir_all(&reports).unwrap();

        std::fs::write(
            reports.join("latest.json"),
            r#"{"status":"PASS","rag":{"recallAt5":1.0,"mrr":0.9167,"latency":{"p95Ms":42.5}},"toolPolicy":{"passRate":1.0},"injection":{"blockRate":1.0,"bypassRate":0.0}}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("baseline-compare-latest.json"),
            r#"{"status":"PASS","baseline":{"version":"2.2.6"},"current":{"version":"5.0.0"},"checks":[{"metric":"rag.recallAt5","baseline":1.0,"current":1.0,"delta":0.0,"status":"PASS"}]}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("skills-v4.2.0.json"),
            r#"{"status":"PASS","score":0.94}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("skills-v4.5.3.json"),
            r#"{"status":"PASS","score":0.98}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("skills-v4.0.0-rc.1.json"),
            r#"{"status":"PASS","score":0.91}"#,
        )
        .unwrap();

        let dashboard = build_eval_dashboard(dir.path());
        assert_eq!(dashboard["ok"], true);
        assert_eq!(dashboard["overallStatus"], "PASS");
        assert_eq!(dashboard["summary"]["ragRecallAt5"], 1.0);
        let skills_trend = dashboard["trends"]["skills"].as_array().unwrap();
        assert_eq!(skills_trend.len(), 3);
        assert_eq!(skills_trend[0]["version"], "4.0.0-rc.1");
        assert_eq!(skills_trend[1]["version"], "4.2.0");
        assert_eq!(skills_trend[2]["version"], "4.5.3");
    }

    #[test]
    fn handles_unavailable_warning_fail_and_score_extractors() {
        let dir = tempfile::tempdir().unwrap();
        let empty = build_eval_dashboard(dir.path());
        assert_eq!(empty["overallStatus"], "UNAVAILABLE");
        assert_eq!(empty["summary"]["reportCount"], 0);

        let reports = dir.path().join("evals").join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("notes.txt"), "ignored").unwrap();
        std::fs::write(
            reports.join("agent-latest.json"),
            r#"{"status":"WARNING","summary":{"agentSuccessRate":0.88}}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("security-latest.json"),
            r#"{"status":"PASS","summary":{"blockRate":0.95,"bypassRate":0.05}}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("media-v1.0.0.json"),
            r#"{"status":"PASS","passRate":0.96,"generatedAt":"2026-12-01T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("browser-v1.0.0.json"),
            r#"{"status":"PASS","summary":{"passed":9,"total":10}}"#,
        )
        .unwrap();
        std::fs::write(
            reports.join("automation-v1.0.0.json"),
            r#"{"status":"FAIL"}"#,
        )
        .unwrap();

        let warn_dash = build_eval_dashboard(dir.path());
        assert_eq!(warn_dash["overallStatus"], "WARNING");
        assert_eq!(warn_dash["summary"]["agentSuccessRate"], 0.88);
        assert_eq!(warn_dash["summary"]["injectionBlockRate"], 0.95);
        assert_eq!(warn_dash["trends"]["media"][0]["score"], 0.96);
        assert_eq!(warn_dash["trends"]["browser"][0]["score"], 0.9);
        assert_eq!(warn_dash["trends"]["automation"][0]["score"], 0.0);

        // Add >16 skill versions to exercise tail truncation and FAIL status precedence
        for i in 1..=18 {
            std::fs::write(
                reports.join(format!("skills-v5.0.{i}.json")),
                r#"{"status":"PASS","summary":{"overallScore":0.9}}"#,
            )
            .unwrap();
        }
        std::fs::write(reports.join("latest.json"), r#"{"status":"FAIL"}"#).unwrap();
        let fail_dash = build_eval_dashboard(dir.path());
        assert_eq!(fail_dash["overallStatus"], "FAIL");
        assert_eq!(fail_dash["trends"]["skills"].as_array().unwrap().len(), 16);
    }
}

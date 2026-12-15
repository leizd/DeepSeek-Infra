//! Single-binary `deepseek-cli` for the Durable Coding & Computer-Use Agent Runtime (ADR-0051).
//!
//! Subcommands:
//!   deepseek-cli run <prompt> [options]
//!   deepseek-cli resume <run_id> [options]
//!   deepseek-cli approve <run_id> [--deny] [--actor <name>] [--workspace <dir>]
//!   deepseek-cli reconcile <run_id> <tool_call_id> --outcome succeeded|failed [--actor <name>] [--summary <text>]
//!   deepseek-cli cancel <run_id> [--reason <text>] [--workspace <dir>]
//!   deepseek-cli status [run_id] [--workspace <dir>] [--json]
//!   deepseek-cli trace <run_id> [--workspace <dir>] [--json]
//!   deepseek-cli worktree <create|status|diff|remove> <run_id> [--workspace <dir>] [--base-ref <ref>]
//!   deepseek-cli sandbox-probe [--json]
//!   deepseek-cli daemon [--listen 127.0.0.1:8095] [--allow-non-loopback] [--workspace <dir>]
//!   deepseek-cli eval [--suite all|coding|sandbox|computer_use] [--corpus-dir <dir>] [--strict] [--out <file>]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use deepseek_policy::coding_agent::{ApprovalMode, CodingRunStatus};
use deepseek_policy::sandbox_policy::{SandboxBackendKind, SandboxNetworkMode};
use deepseek_worker::coding_agent::daemon::serve_daemon;
use deepseek_worker::coding_agent::eval::{default_corpus_dir, run_eval_suites};
use deepseek_worker::coding_agent::{
    CodingAgentConfig, CodingAgentRuntime, CodingPlanner, OpenAiCompatiblePlanner, PlannerStep,
    ScriptedPlanner,
};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match dispatch(&args).await {
        Ok(code) => code,
        Err((code, message)) => {
            eprintln!("error: {message}");
            code
        }
    }
}

fn print_usage() {
    println!(
        "deepseek-cli (Durable Coding & Computer-Use Agent Runtime)\n\
         \n\
         USAGE:\n\
           deepseek-cli run <prompt> [--workspace DIR] [--run-id ID] [--worktree] [--base-ref REF]\n\
                                     [--approval-mode interactive|auto-safe|non-interactive|auto-all]\n\
                                     [--sandbox-backend auto|...] [--gateway-url URL] [--model MODEL]\n\
           deepseek-cli resume <run_id> [--workspace DIR] [--gateway-url URL] [--model MODEL]\n\
           deepseek-cli approve <run_id> [--deny] [--actor NAME] [--workspace DIR]\n\
           deepseek-cli reconcile <run_id> <tool_call_id> --outcome succeeded|failed [--actor NAME] [--summary TEXT] [--workspace DIR]\n\
           deepseek-cli cancel <run_id> [--reason TEXT] [--workspace DIR]\n\
           deepseek-cli status [run_id] [--workspace DIR] [--json]\n\
           deepseek-cli trace <run_id> [--workspace DIR] [--json]\n\
           deepseek-cli worktree <create|status|diff|remove> <run_id> [--workspace DIR] [--base-ref REF]\n\
           deepseek-cli sandbox-probe [--workspace DIR] [--json]\n\
           deepseek-cli daemon [--listen 127.0.0.1:8095] [--allow-non-loopback] [--workspace DIR]\n\
           deepseek-cli eval [--suite all|coding|sandbox|computer_use] [--corpus-dir DIR] [--strict] [--out FILE]"
    );
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{name}=")) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn resolve_workspace(args: &[String]) -> PathBuf {
    flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn build_config(args: &[String]) -> CodingAgentConfig {
    let workspace = resolve_workspace(args);
    let mut cfg = CodingAgentConfig::for_workspace(workspace);
    if let Some(mode) = flag_value(args, "--approval-mode") {
        cfg.approval_mode = ApprovalMode::parse(&mode);
    }
    if let Some(backend) = flag_value(args, "--sandbox-backend") {
        if let Some(parsed) = SandboxBackendKind::parse_str(&backend) {
            cfg.sandbox_backend = parsed;
        }
    }
    if let Some(net) = flag_value(args, "--network-mode") {
        if let Some(parsed) = SandboxNetworkMode::parse_str(&net) {
            cfg.network_mode = parsed;
        }
    }
    if has_flag(args, "--worktree") {
        cfg.use_worktree = true;
    }
    if let Some(base_ref) = flag_value(args, "--base-ref") {
        cfg.base_ref = base_ref;
    }
    if let Some(url) = flag_value(args, "--gateway-url") {
        cfg.llm_base_url = Some(url);
    }
    if let Some(model) = flag_value(args, "--model") {
        cfg.llm_model = model;
    }
    if has_flag(args, "--allow-local-dev") {
        cfg.allow_local_dev = true;
    }
    cfg
}

fn build_planner(cfg: &CodingAgentConfig, prompt: &str) -> Box<dyn CodingPlanner> {
    if let Some(base_url) = &cfg.llm_base_url {
        Box::new(OpenAiCompatiblePlanner::new(
            base_url.clone(),
            cfg.llm_api_key.clone(),
            cfg.llm_model.clone(),
        ))
    } else {
        Box::new(ScriptedPlanner::new(vec![PlannerStep::FinalAnswer {
            output: format!(
                "Recorded durable coding session without upstream LLM (set --gateway-url or DEEPSEEK_GATEWAY_URL to connect model): {prompt}"
            ),
        }]))
    }
}

fn generate_run_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("run_{ms}_{}", std::process::id())
}

async fn dispatch(args: &[String]) -> Result<ExitCode, (ExitCode, String)> {
    let sub = args[0].as_str();
    let rest = &args[1..];
    match sub {
        "run" => {
            let prompt = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .cloned()
                .ok_or_else(|| {
                    (
                        ExitCode::from(2),
                        "run requires a <prompt> argument".to_string(),
                    )
                })?;
            let cfg = build_config(rest);
            let run_id = flag_value(rest, "--run-id").unwrap_or_else(generate_run_id);
            let session_id =
                flag_value(rest, "--session-id").unwrap_or_else(|| format!("sess_{run_id}"));
            let planner = build_planner(&cfg, &prompt);
            let runtime = CodingAgentRuntime::open(cfg).map_err(|e| (ExitCode::from(1), e))?;
            let state = tokio::select! {
                res = runtime.start_run(&run_id, &session_id, &prompt, planner.as_ref()) => {
                    res.map_err(|e| (ExitCode::from(1), e))?
                }
                _ = tokio::signal::ctrl_c() => {
                    let _ = runtime.cancel_run(&run_id, "sigint").await;
                    return Ok(ExitCode::from(130));
                }
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(match state.status {
                CodingRunStatus::Completed | CodingRunStatus::WaitingApproval => ExitCode::SUCCESS,
                CodingRunStatus::Cancelled => ExitCode::from(130),
                _ => ExitCode::from(1),
            })
        }
        "resume" => {
            let run_id = rest
                .first()
                .filter(|a| !a.starts_with('-'))
                .cloned()
                .ok_or_else(|| (ExitCode::from(2), "resume requires <run_id>".to_string()))?;
            let cfg = build_config(rest);
            let runtime =
                CodingAgentRuntime::open(cfg.clone()).map_err(|e| (ExitCode::from(1), e))?;
            let existing = runtime
                .store()
                .load_state(&run_id)
                .map_err(|e| (ExitCode::from(1), e))?;
            let planner = build_planner(&cfg, &existing.prompt);
            let state = runtime
                .resume_run(&run_id, planner.as_ref())
                .await
                .map_err(|e| (ExitCode::from(1), e))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "approve" => {
            let run_id = rest
                .first()
                .filter(|a| !a.starts_with('-'))
                .cloned()
                .ok_or_else(|| (ExitCode::from(2), "approve requires <run_id>".to_string()))?;
            let approved = !has_flag(rest, "--deny");
            let actor = flag_value(rest, "--actor").unwrap_or_else(|| "operator".to_string());
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            let state = runtime
                .approve_pending(&run_id, approved, &actor)
                .map_err(|e| (ExitCode::from(1), e))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "reconcile" => {
            if rest.len() < 2 {
                return Err((
                    ExitCode::from(2),
                    "reconcile requires <run_id> <tool_call_id> --outcome succeeded|failed"
                        .to_string(),
                ));
            }
            let run_id = &rest[0];
            let tool_call_id = &rest[1];
            let outcome = flag_value(rest, "--outcome").unwrap_or_default();
            let succeeded = match outcome.as_str() {
                "succeeded" => true,
                "failed" => false,
                _ => {
                    return Err((
                        ExitCode::from(2),
                        "--outcome must be 'succeeded' or 'failed'".to_string(),
                    ));
                }
            };
            let actor = flag_value(rest, "--actor").unwrap_or_else(|| "operator".to_string());
            let summary =
                flag_value(rest, "--summary").unwrap_or_else(|| "reconciled via cli".to_string());
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            let state = runtime
                .reconcile_effect_unknown(run_id, tool_call_id, succeeded, &actor, &summary)
                .map_err(|e| (ExitCode::from(1), e))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "cancel" => {
            let run_id = rest
                .first()
                .filter(|a| !a.starts_with('-'))
                .cloned()
                .ok_or_else(|| (ExitCode::from(2), "cancel requires <run_id>".to_string()))?;
            let reason = flag_value(rest, "--reason").unwrap_or_else(|| "cancelled_by_cli".into());
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            let state = runtime
                .cancel_run(&run_id, &reason)
                .await
                .map_err(|e| (ExitCode::from(1), e))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "status" => {
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            if let Some(run_id) = rest.first().filter(|a| !a.starts_with('-')) {
                let state = runtime
                    .store()
                    .load_state(run_id)
                    .map_err(|e| (ExitCode::from(1), e))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                let runs = runtime
                    .store()
                    .list_runs()
                    .map_err(|e| (ExitCode::from(1), e))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&runs).unwrap_or_else(|_| "[]".to_string())
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "trace" => {
            let run_id = rest
                .first()
                .filter(|a| !a.starts_with('-'))
                .cloned()
                .ok_or_else(|| (ExitCode::from(2), "trace requires <run_id>".to_string()))?;
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            let state = runtime
                .store()
                .load_state(&run_id)
                .map_err(|e| (ExitCode::from(1), e))?;
            let (events, _) = runtime
                .store()
                .load_events(&run_id)
                .map_err(|e| (ExitCode::from(1), e))?;
            let trace = state.project_trace_timeline(&events);
            println!(
                "{}",
                serde_json::to_string_pretty(&trace).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "worktree" => {
            if rest.len() < 2 {
                return Err((
                    ExitCode::from(2),
                    "worktree requires <create|status|diff|remove> <run_id>".to_string(),
                ));
            }
            let op = rest[0].as_str();
            let run_id = &rest[1];
            let cfg = build_config(rest);
            let repo_root = cfg.workspace_root.clone();
            let base_ref = cfg.base_ref.clone();
            let runtime = CodingAgentRuntime::open(cfg).map_err(|e| (ExitCode::from(1), e))?;
            match op {
                "create" => {
                    let info = runtime
                        .worktrees()
                        .create_or_attach(&repo_root, run_id, &base_ref)
                        .await
                        .map_err(|e| (ExitCode::from(1), e.to_string()))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&info).unwrap_or_else(|_| "{}".to_string())
                    );
                }
                "status" => {
                    let path = runtime.worktrees().worktrees_root().join(run_id);
                    let st = runtime
                        .worktrees()
                        .status(&path)
                        .await
                        .map_err(|e| (ExitCode::from(1), e.to_string()))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string())
                    );
                }
                "diff" => {
                    let path = runtime.worktrees().worktrees_root().join(run_id);
                    let diff = runtime
                        .worktrees()
                        .diff(&path, 256 * 1024)
                        .await
                        .map_err(|e| (ExitCode::from(1), e.to_string()))?;
                    println!("{diff}");
                }
                "remove" => {
                    let removed = runtime
                        .worktrees()
                        .remove(&repo_root, run_id)
                        .await
                        .map_err(|e| (ExitCode::from(1), e.to_string()))?;
                    println!("{{\"removed\": {removed}}}");
                }
                other => {
                    return Err((
                        ExitCode::from(2),
                        format!("unknown worktree subcommand: {other}"),
                    ));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "sandbox-probe" => {
            let runtime =
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?;
            let probe = runtime.sandbox().probe();
            println!(
                "{}",
                serde_json::to_string_pretty(&probe).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(ExitCode::SUCCESS)
        }
        "daemon" => {
            let listen_raw =
                flag_value(rest, "--listen").unwrap_or_else(|| "127.0.0.1:8095".to_string());
            let listen: SocketAddr = listen_raw.parse().map_err(|e| {
                (
                    ExitCode::from(2),
                    format!("invalid --listen address '{listen_raw}': {e}"),
                )
            })?;
            let allow_non_loopback = has_flag(rest, "--allow-non-loopback");
            let runtime = Arc::new(
                CodingAgentRuntime::open(build_config(rest)).map_err(|e| (ExitCode::from(1), e))?,
            );
            eprintln!("deepseek-cli daemon listening on http://{listen}");
            serve_daemon(runtime, listen, allow_non_loopback)
                .await
                .map_err(|e| (ExitCode::from(1), e))?;
            Ok(ExitCode::SUCCESS)
        }
        "eval" => {
            let suite = flag_value(rest, "--suite").unwrap_or_else(|| "all".to_string());
            let corpus_dir = flag_value(rest, "--corpus-dir")
                .map(PathBuf::from)
                .unwrap_or_else(default_corpus_dir);
            let strict = has_flag(rest, "--strict");
            let report = run_eval_suites(&corpus_dir, &suite)
                .await
                .map_err(|e| (ExitCode::from(1), e))?;
            let encoded =
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
            if let Some(out_path) = flag_value(rest, "--out") {
                if let Some(parent) = PathBuf::from(&out_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&out_path, &encoded)
                    .map_err(|e| (ExitCode::from(1), format!("write eval report failed: {e}")))?;
            }
            println!("{encoded}");
            if strict && !report.all_gates_passed {
                return Ok(ExitCode::from(1));
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err((
            ExitCode::from(2),
            format!("unknown subcommand '{other}'; run 'deepseek-cli --help'"),
        )),
    }
}

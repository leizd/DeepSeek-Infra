//! A2A lifecycle bridge to the Go-owned durable task controller over mTLS gRPC.
//! No task database or execution epoch is written by the Rust edge.

use crate::{
    a2a_hub, a2a_runner,
    a2a_stream::{self, TaskCursor, error, frame, response_body, result},
    a2a_wire::{self, Wire},
};
use axum::{
    Json,
    body::Body,
    http::{HeaderName, HeaderValue},
    response::{IntoResponse, Response},
};
use deepseek_policy::{
    core_utils::{python_int_opt, python_truthy, text_or_empty},
    entropy::{Entropy, SystemEntropy},
};
use deepseek_protocol::generated::deepseek::{
    agent::v1::{
        A2aFinishRequest, A2aListFilter, A2aSubmitRequest, A2aTaskRef, A2aTaskSnapshot,
        a2a_task_control_client::A2aTaskControlClient,
    },
    common::v1::ActionFence,
};
use serde_json::{Value, json};
use std::time::Duration;
use tonic::{
    Code, Status,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity},
};

type Client = A2aTaskControlClient<Channel>;
const ENV: [&str; 5] = [
    "DEEPSEEK_A2A_CONTROL_URL",
    "DEEPSEEK_A2A_TLS_CA",
    "DEEPSEEK_A2A_TLS_SERVER_NAME",
    "DEEPSEEK_A2A_TLS_CERT",
    "DEEPSEEK_A2A_TLS_KEY",
];

pub fn configured() -> bool {
    ENV.iter()
        .any(|name| std::env::var(name).is_ok_and(|s| !s.trim().is_empty()))
}

async fn connect() -> Result<Client, Status> {
    let fields: Vec<String> = ENV
        .iter()
        .map(|name| std::env::var(name).unwrap_or_default().trim().to_string())
        .collect();
    if fields.iter().any(String::is_empty) || !fields[0].starts_with("https://") {
        return Err(Status::unavailable(
            "Native A2A control requires complete mTLS configuration",
        ));
    }
    let unavailable = || Status::unavailable("Native A2A control unavailable");
    let ca = tokio::fs::read(&fields[1])
        .await
        .map_err(|_| unavailable())?;
    let cert = tokio::fs::read(&fields[3])
        .await
        .map_err(|_| unavailable())?;
    let key = tokio::fs::read(&fields[4])
        .await
        .map_err(|_| unavailable())?;
    let tls = ClientTlsConfig::new()
        .domain_name(&fields[2])
        .ca_certificate(Certificate::from_pem(ca))
        .identity(Identity::from_pem(cert, key));
    let endpoint = Endpoint::from_shared(fields[0].clone())
        .map_err(|_| unavailable())?
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .tls_config(tls)
        .map_err(|_| unavailable())?;
    let channel = endpoint.connect().await.map_err(|_| unavailable())?;
    Ok(Client::new(channel).max_decoding_message_size(2 << 20))
}

fn public_task(snapshot: A2aTaskSnapshot) -> Result<Value, Status> {
    let task: Value = serde_json::from_slice(&snapshot.public_task_json)
        .map_err(|_| Status::data_loss("Invalid A2A task snapshot"))?;
    if task["id"] != snapshot.task_id
        || task["status"]["state"] != snapshot.state
        || !task["artifactChunks"].is_array()
        || !task["history"].is_array()
    {
        return Err(Status::data_loss("Invalid A2A task snapshot"));
    }
    Ok(task)
}

fn rpc_error(id: &Value, status: Status) -> Value {
    let code = match status.code() {
        Code::NotFound => -32001,
        Code::InvalidArgument => -32602,
        Code::FailedPrecondition => -32002,
        _ => -32603,
    };
    error(id, code, status.message())
}

fn error_response(value: Value, stream: bool) -> Response {
    if stream {
        response_body(Body::from_stream(futures_util::stream::once(async move {
            frame(value)
        })))
    } else {
        Json(value).into_response()
    }
}

fn string_value(value: Option<&Value>) -> String {
    text_or_empty(value)
}

pub async fn handle_bytes(body: &[u8], agent_id: &str) -> Response {
    handle_versioned(body, agent_id, "http://127.0.0.1:8000", Wire::V03).await
}

fn with_version_header(mut response: Response, wire: Wire) -> Response {
    response.headers_mut().insert(
        HeaderName::from_static("a2a-version"),
        HeaderValue::from_static(wire.version_header()),
    );
    response
}

pub(super) async fn handle_versioned(
    body: &[u8],
    agent_id: &str,
    base_url: &str,
    wire: Wire,
) -> Response {
    let response = handle_versioned_inner(body, agent_id, base_url, wire).await;
    with_version_header(response, wire)
}

async fn handle_versioned_inner(
    body: &[u8],
    agent_id: &str,
    base_url: &str,
    wire: Wire,
) -> Response {
    let mut message: Value = match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Value::Object(fields),
        _ => {
            return Json(a2a_hub::handle_a2a_bytes(body, agent_id, base_url)).into_response();
        }
    };
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    if wire == Wire::V1 {
        if message["jsonrpc"] != "2.0" || !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Json(error(&id, -32600, "Invalid JSON-RPC request")).into_response();
        }
        if let Err((code, detail)) = wire.translate(&mut message) {
            return Json(error(&id, code, detail)).into_response();
        }
    }
    let method = message["method"].as_str().unwrap_or("");
    let stream = a2a_stream::is_stream_request(&message);
    if !stream && message["jsonrpc"] != "2.0" {
        return Json(a2a_hub::handle_a2a_message(&message, agent_id, base_url)).into_response();
    }
    if method == "agent/getAuthenticatedExtendedCard" {
        return match a2a_hub::agent_card(agent_id, base_url) {
            Ok(card) => Json(result(&id, wire.card(card))).into_response(),
            Err(detail) => Json(error(&id, -32001, &detail)).into_response(),
        };
    }
    if !matches!(
        method,
        "message/send"
            | "message/stream"
            | "tasks/get"
            | "tasks/cancel"
            | "tasks/list"
            | "tasks/resubscribe"
    ) {
        return Json(a2a_hub::handle_a2a_message(&message, agent_id, base_url)).into_response();
    }
    let mut client = match connect().await {
        Ok(client) => client,
        Err(status) => return error_response(rpc_error(&id, status), stream),
    };
    let params = message.get("params").cloned().unwrap_or(json!({}));
    if matches!(method, "message/send" | "message/stream") {
        let agent = match a2a_hub::resolve_agent_id(agent_id) {
            Ok(agent) => agent,
            Err(reason) => {
                return error_response(
                    error(&id, if stream { -32602 } else { -32001 }, &reason),
                    stream,
                );
            }
        };
        let text = a2a_hub::text_from_message(params.get("message"));
        if text.is_empty() {
            return error_response(
                error(&id, -32602, "message.parts must contain non-empty text"),
                stream,
            );
        }
        let action_id = if wire == Wire::V1 {
            let message_id = params["message"]["messageId"]
                .as_str()
                .expect("validated messageId");
            a2a_wire::submission_id(&agent, message_id)
        } else {
            match SystemEntropy.new_file_id() {
                Ok(nonce) => format!("task_{}", nonce.chars().take(24).collect::<String>()),
                Err(_) => {
                    return error_response(
                        error(&id, -32603, "Task identity generation failed"),
                        stream,
                    );
                }
            }
        };
        let proposal = A2aSubmitRequest {
            agent_id: agent.clone(),
            context_id: string_value(
                params
                    .get("contextId")
                    .filter(|v| python_truthy(v))
                    .or_else(|| params["message"].get("contextId")),
            ),
            message_json: serde_json::to_vec(&params["message"]).expect("JSON value"),
            fence: Some(ActionFence {
                action_id,
                execution_epoch: 0,
            }),
        };
        let task = match client
            .submit(proposal)
            .await
            .and_then(|response| public_task(response.into_inner()))
        {
            Ok(task) => task,
            Err(status) => return error_response(rpc_error(&id, status), stream),
        };
        let task_id = task["id"].as_str().expect("validated task id").to_string();
        let task_context_id = task["contextId"].as_str().unwrap_or("").to_string();
        if task["status"]["state"] == "submitted" {
            let execution_client = client.clone();
            let submitted_id = task_id.clone();
            tokio::spawn(async move {
                execute(execution_client, submitted_id, agent, task_context_id, text).await;
            });
        }
        if stream {
            stream_task(client, id, task, -1, wire)
        } else if wire == Wire::V1 {
            let configuration = &params["configuration"];
            let task = if configuration["returnImmediately"] == true {
                task
            } else {
                match tokio::time::timeout(Duration::from_secs(120), wait_for_task(&mut client, task)).await {
                    Ok(Ok(task)) => task,
                    Ok(Err(status)) => return error_response(rpc_error(&id, status), false),
                    Err(_) => return Json(json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32603, "message": "Task still running", "data": {"taskId": task_id}},
                    })).into_response(),
                }
            };
            let task = a2a_hub::public_task(&task, configuration["historyLength"].as_i64());
            Json(result(&id, wire.submitted(task))).into_response()
        } else {
            Json(result(&id, task)).into_response()
        }
    } else if method == "tasks/list" {
        let limit = python_int_opt(params.get("limit"))
            .filter(|n| *n != 0)
            .unwrap_or(20)
            .clamp(1, 200) as i32;
        let filter_context = params
            .get("contextId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let history_length = params.get("historyLength").and_then(Value::as_i64);
        let fetch_limit = if filter_context.is_some() { 200 } else { limit };
        match client.list(A2aListFilter { limit: fetch_limit }).await {
            Ok(reply) => match reply
                .into_inner()
                .tasks
                .into_iter()
                .map(public_task)
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(tasks) => {
                    let filtered: Vec<Value> = tasks
                        .into_iter()
                        .filter(|task| {
                            filter_context.is_none_or(|ctx| task["contextId"].as_str() == Some(ctx))
                        })
                        .take(limit as usize)
                        .map(|task| wire.task(a2a_hub::public_task(&task, history_length)))
                        .collect();
                    Json(result(&id, json!({"tasks": filtered}))).into_response()
                }
                Err(status) => error_response(rpc_error(&id, status), false),
            },
            Err(status) => error_response(rpc_error(&id, status), false),
        }
    } else {
        let task_id = string_value(params.get("id")).trim().to_string();
        if task_id.is_empty() {
            return error_response(error(&id, -32602, "id is required"), stream);
        }
        let reference = A2aTaskRef { task_id };
        let reply = if method == "tasks/cancel" {
            client.cancel(reference).await
        } else {
            client.get(reference).await
        };
        match reply.and_then(|response| public_task(response.into_inner())) {
            Ok(task) if stream => stream_task(
                client,
                id,
                task,
                python_int_opt(params.get("afterChunkIndex")).unwrap_or(-1),
                wire,
            ),
            Ok(task) => Json(result(
                &id,
                wire.task(a2a_hub::public_task(
                    &task,
                    params.get("historyLength").and_then(Value::as_i64),
                )),
            ))
            .into_response(),
            Err(status) => error_response(rpc_error(&id, status), stream),
        }
    }
}

async fn wait_for_task(client: &mut Client, mut task: Value) -> Result<Value, Status> {
    let task_id = task["id"].as_str().expect("validated task ID").to_string();
    while matches!(
        task["status"]["state"].as_str(),
        Some("submitted" | "working")
    ) {
        tokio::time::sleep(Duration::from_millis(250)).await;
        task = client
            .get(A2aTaskRef {
                task_id: task_id.clone(),
            })
            .await
            .and_then(|response| public_task(response.into_inner()))?;
    }
    Ok(task)
}

async fn execute(
    mut client: Client,
    task_id: String,
    agent: String,
    context_id: String,
    text: String,
) {
    let claim = match client
        .claim(A2aTaskRef {
            task_id: task_id.clone(),
        })
        .await
    {
        Ok(reply) => reply.into_inner(),
        Err(_) => return,
    };
    let Some(execution) = claim.execution else {
        return;
    };
    let prior_history = if context_id.trim().is_empty() {
        Vec::new()
    } else {
        match client.list(A2aListFilter { limit: 50 }).await {
            Ok(reply) => {
                let tasks: Vec<Value> = reply
                    .into_inner()
                    .tasks
                    .into_iter()
                    .filter_map(|snap| public_task(snap).ok())
                    .collect();
                a2a_hub::extract_context_history(&tasks, &agent, &context_id, &task_id)
            }
            Err(_) => Vec::new(),
        }
    };
    let started = std::time::Instant::now();
    let outcome = {
        let run = a2a_runner::run_native_a2a_with_history(&agent, &text, &prior_history);
        tokio::pin!(run);
        let mut renew = tokio::time::interval(Duration::from_secs(5));
        renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        renew.tick().await;
        loop {
            tokio::select! {
                result = &mut run => break result,
                _ = renew.tick() => {
                    match client.renew(execution.clone()).await {
                        Ok(reply) if reply.get_ref().state == "canceling" => break Err("canceled".to_string()),
                        Ok(_) => {},
                        // Loss of Go authority cancels further native execution. The
                        // durable lease determines recovery; never resubmit the task.
                        Err(_) => return,
                    }
                }
            }
        }
    };
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let (status_str, out_val, err_str) = match &outcome {
        Ok(answer) => ("completed", json!({"output": answer}), String::new()),
        Err(error) if error == "canceled" => ("canceled", Value::Null, error.clone()),
        Err(error) => ("failed", Value::Null, error.clone()),
    };
    let (content, failure) = match outcome {
        Ok(text) => (text, String::new()),
        Err(error) => (String::new(), error),
    };
    // If a commit acknowledgement is lost, the public Get/resubscribe path reads
    // the durable record. An uncertain finish never causes another execution.
    let _ = client
        .finish(A2aFinishRequest {
            fence: execution.fence,
            execution_token: execution.execution_token,
            content,
            failure,
        })
        .await;
    let root = crate::data_routes::workspace_root();
    let trace_task_id = task_id;
    let trace_agent = agent;
    let trace_ctx = context_id;
    let trace_text = text;
    let _ = tokio::task::spawn_blocking(move || {
        crate::trace_writer::record_complete_trace(
            &root,
            crate::trace_writer::TraceRecordInput {
                kind: "a2a",
                title: &format!("a2a:{trace_agent}"),
                status: status_str,
                duration_ms,
                metadata: &json!({
                    "taskId": trace_task_id,
                    "agentId": trace_agent,
                    "contextId": trace_ctx,
                }),
                span_name: &format!("a2a.{trace_agent}"),
                span_kind: "a2a_task",
                input: &json!({"agentId": trace_agent, "contextId": trace_ctx, "text": trace_text}),
                output: &out_val,
                error: &err_str,
            },
        );
    })
    .await;
}

fn stream_task(mut client: Client, id: Value, task: Value, after: i64, wire: Wire) -> Response {
    let stream = async_stream::stream! {
        let task_id = task["id"].as_str().expect("validated task id").to_string();
        let mut cursor = TaskCursor::new(&task, after);
        yield frame(result(&id,wire.submitted(task)));
        loop {
            let current = match client.get(A2aTaskRef { task_id: task_id.clone() }).await.and_then(|reply|public_task(reply.into_inner())) {
                Ok(task)=>task,
                Err(status)=>{ yield frame(rpc_error(&id,status)); break; }
            };
            let (events, terminal) = cursor.events(&id,&current);
            for event in events { yield frame(wire.stream_event(event)); }
            if terminal { break; }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    response_body(Body::from_stream(stream))
}

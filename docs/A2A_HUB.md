# Native A2A JSON-RPC mesh (`POST /a2a`)

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

> In 5.0 the Rust gateway exposes A2A and the Go control plane owns durable task state. The status and individual probes below record the earlier porting checkpoint. [Current API](API.md) · [Release evidence](EVIDENCE_INDEX.md)

Status: **wired for discovery, Go-owned durable task lifecycle, native chat execution, and SSE.**

## A2A 1.0 clients

Send `A2A-Version: 1.0` to `/.well-known/agent-card.json` (or `/.well-known/agent.json`, `/a2a/agents/:id`, or `/a2a/agents/:id/.well-known/agent-card.json`) and use the JSON-RPC endpoint listed in `supportedInterfaces`. Set `DEEPSEEK_A2A_PUBLIC_ORIGIN` to the public HTTP or HTTPS origin when clients connect through a reverse proxy or from another host. The default discovery address uses the launcher's loopback port. Configure the gateway bearer token on remote clients. [A2A specification](https://a2a-protocol.org/v1.0.0/specification/)

Configure `DEEPSEEK_A2A_MODEL` (or per-agent `DEEPSEEK_A2A_MODEL_<AGENT>`, e.g. `DEEPSEEK_A2A_MODEL_CODER`) to route A2A agent turns to any configured multi-provider backend (`openai/*`, `anthropic/*`, `gemini/*`, `ollama/*`, `vllm/*`, `route/auto`) or local GGUF (`llama/*`). `DEEPSEEK_A2A_LOCAL_MODEL` continues to route `/a2a/agents/reasoner` locally (set `DEEPSEEK_A2A_LOCAL_MODEL_ALL=true` to apply to all built-in agents). Reusing a `contextId` replays bounded prior completed turns for multi-turn continuity, and Go-backed runs record native `a2a` traces.

The opt-in `local_ai_models` CI run sends a streaming task from LangGraph and a blocking task from CrewAI using the A2A SDK. Each client reads back its stored answer from the native task plane. The run also checks an authenticated MCP connection with Claude Code. The clients run alongside the installed model pack in a loopback-only network namespace. [A2A Python SDK](https://a2a-protocol.org/latest/sdk/python/api/a2a.client.html) · [LangGraph Graph API](https://docs.langchain.com/oss/python/langgraph/graph-api) · [CrewAI Flows](https://docs.crewai.com/en/concepts/flows) · [Claude Code MCP](https://code.claude.com/docs/en/mcp)

The interface supports `SendMessage`, `SendStreamingMessage`, `GetTask`, `CancelTask`, `SubscribeToTask`, `ListTasks` (with optional `pageSize`/`limit` and `contextId` filtering), and `GetExtendedAgentCard`. Send text and/or structured JSON `data` parts with `ROLE_USER` and a unique `messageId`. A retry with the same message identity and payload reads the original durable task. `SendMessage` waits for settlement by default. Set `configuration.returnImmediately` to receive the durable task reference as soon as it is available.

## Outbound A2A peer federation (`a2a_client`)

Configure `A2A_EXTERNAL_PEERS` (JSON array of `{name, url, protocolVersion?, authToken?, authTokenEnv?, timeoutSeconds?, agentCardPath?}`) to discover and delegate tasks to external LangGraph, CrewAI, ADK, or peer DeepSeek Infra A2A servers over A2A v1.0 or v0.3.0 (blocking or SSE streaming):

- `GET /api/a2a/peers` — Agent Card discovery, negotiated version, skills, and circuit breaker status
- `POST /api/a2a/peers/:peer/delegate` — delegate text or structured `data` payloads with prompt-injection sanitization, native `a2a_outbound` traces, and `a2a_external` audit logs
- `GET /api/a2a/peers/:peer/tasks/:task_id` & `POST /api/a2a/peers/:peer/tasks/:task_id/cancel` — inspect or cancel remote peer tasks
- Automatic tool bridging as `a2a__<peer>` inside `ToolRoundExecutor` (chat tool loop) and `/mcp` `tools/list` + `tools/call`, gated by `ToolPolicy`

Remote non-loopback peer URLs require HTTPS unless `A2A_CLIENT_ALLOW_PRIVATE_HTTP=true` is explicitly configured.

## A2A 0.3 clients

`deepseek-gateway::a2a_hub` and `a2a_stream` implement these A2A methods:

- `GET /.well-known/agent-card.json` — orchestrator Agent Card (protocol 0.3.0)
- `GET /a2a/agents` — orchestrator + researcher/coder/reasoner/critic
- `POST /a2a` and `POST /a2a/agents/{id}`
  - `message/send`, `tasks/get`, `tasks/cancel`, `tasks/list`
  - `agent/getAuthenticatedExtendedCard`
  - `message/stream`, `tasks/resubscribe` (SSE)

`message/send` creates a task. Tests may inject a completion function. The
HTTP default is `a2a_runner::run_native_a2a`: capability-scoped tools + the
native chat tool loop. A missing `DEEPSEEK_API_KEY` fails the task with
`A2A upstream is not configured (DEEPSEEK_API_KEY)` rather than inventing an
answer.

The SSE body starts with the public task snapshot, emits `artifact-update`
events for progress and the answer, then ends with a `status-update` whose
`final` is true for completed, failed, or canceled tasks. It does not emit an
OpenAI `[DONE]` marker. `tasks/resubscribe` accepts `id` and `afterChunkIndex`;
only artifact updates with a greater index are replayed, followed by the
current terminal status. The initial snapshot still contains the task history
and stored chunks, matching Python. JSON-RPC IDs are retained on every event.

Disconnecting drops the stream subscription, without canceling the task.
Cancellation is best-effort at the upstream boundary: an accepted cancellation
discards a late answer. Task start, cancel, and completion mutate the same
locked record, preventing a stale completion from overwriting cancellation.
Production authentication applies to both stream methods; `A2A_ENABLED=false`
rejects RPC requests before submission. Go's public A2A flags advertise streaming.

## Durable control boundary

The native gateway uses `a2a_control` and `proto/agent/v1/a2a.proto` when the
control connection is configured. Go alone writes `a2a.sqlite3` in an isolated
directory; the gateway never writes that database or Python's `.a2a` files.
SQLite commits task state, history, and chunks atomically with full synchronous
WAL writes. An OS file lock admits only one controller process. A second
controller cannot recover the first controller's live tasks. Foreign schemas,
corrupt records, and nonregular database/lock/sidecar entries are rejected.

Configure `deepseekd` with all five settings (partial configuration is fatal):

| Setting | Meaning |
| --- | --- |
| `DEEPSEEKD_A2A_LISTEN` | Private gRPC listener, for example `127.0.0.1:8091` |
| `DEEPSEEKD_A2A_STORE` | Isolated Go-owned task directory; Python state paths are rejected |
| `DEEPSEEKD_A2A_TLS_CERT` | Server certificate PEM |
| `DEEPSEEKD_A2A_TLS_KEY` | Server private key PEM |
| `DEEPSEEKD_A2A_TLS_CA` | CA PEM used to verify client certificates |

Configure the Rust edge with `DEEPSEEK_A2A_CONTROL_URL` (HTTPS),
`DEEPSEEK_A2A_TLS_SERVER_NAME`, `DEEPSEEK_A2A_TLS_CA`,
`DEEPSEEK_A2A_TLS_CERT`, and `DEEPSEEK_A2A_TLS_KEY`. The transport requires mTLS;
there is no plaintext or local-task fallback on connection/configuration errors.
In `python_disabled` mode, an absent control configuration returns HTTP 503
`NATIVE_A2A_CONTROL_NOT_CONFIGURED`. At this migration checkpoint the old
process-local hub remained available for qualification while Python still owned
the default production entry; the [5.0.0 GA assessment](../release/native_runtime_5_0_evidence_v1.json)
records the subsequent Rust gateway and Go control-plane ownership.

Go installs epoch 1 for an immutable submission identity. A claim issues an
execution token, persists only its digest, and starts a 45-second lease. The
Rust executor renews every five seconds. Finish requires the exact Go-issued
task/epoch/token and a live lease. Get/List/public JSON never expose the token.
Cancellation discards a late answer. A controller restart preserves completed
snapshots and marks unfinished tasks failed with the Python restart message.
An executor crash expires its lease and fails the task; neither path reruns it.
This does not assert that a failed upstream operation had no external effects.

SSE uses the same cursor/event encoder for both implementations. The durable
path reads the Go snapshot every 250 ms while subscribed. Gateway and controller
restarts preserve the completed snapshot and resume cursor. Python mutations in
the declared `a2a_task_lifecycle` domain are mechanically denied under
`go_authoritative` and `python_disabled`, before submission, cancellation,
in-memory updates, or persistence.

## Remaining gaps at the porting checkpoint

> Historical porting checkpoint: these gaps were recorded before the 5.0.0
ownership promotion. Current authority is in the [ownership matrix](../release/native_runtime_ownership_v1.json)
and [5.0.0 GA assessment](../release/native_runtime_5_0_evidence_v1.json).

The default service/desktop/Android entry still needed native cutover. Migration
of existing Python task files, peer-client calls, full coercion/error parity,
A2A trace/disconnect metrics, retention/eviction policy, and broader acceptance
remained. The optional Go service was isolated qualification inside the shadow
daemon, not yet a completed production control-plane cutover. Whole-Go statement
coverage was **95.003059% (4658/4903)**, just above the unchanged **95.0%** local
gate, and exact-head CI remained outstanding. The gate read raw profile counts,
so rounded Go output could not admit a result below the threshold.

## Verification

- `a2a_hub::tests::agent_cards_cover_orchestrator_and_workers`
- `message_send_runs_injected_runner`
- `GET /.well-known/agent-card.json` returns the orchestrator card
- `tests/a2a_stream.rs`: completion, failure, cancellation after work starts,
  disconnect/resubscribe, cursor coercion, in-band errors, and real loopback
  HTTP through the production router and native runner (including auth/disable).
- `terminal_streams_match_python_oracle_for_all_resume_cursors`: 12 semantic
  event comparisons against the actual Python SSE generator. Fixtures are
  regenerated/checked by `python tasks/native-runtime/a2a_stream_oracle.py`
  (`--write` to regenerate). This compares decoded JSON, not object key order.
- `go/internal/a2a`: single-writer exclusion, claim fencing, expiry, cancellation,
  durable idempotency, corrupt-store recovery rollback, write-failure atomicity,
  foreign schema rejection, real mTLS RPC, leaf/issuer certificate expiry (including an already-open real mTLS connection),
  damaged SQLite page rollback, competing SQLite locks, and lifecycle tests.
- `tasks/native-runtime/a2a_restart_e2e.py` starts actual Go/Rust binaries and a
  controlled loopback HTTP provider, kills both native processes while idle and
  executing, waits for a real 45-second lease to expire, and asserts no repeated
  provider request. `artifacts/a2a-control-restart-proof.json` records the nine
  passing checks, killed PIDs/exit codes, and binary hashes. This is local A2A
  process evidence, not MinIO/provider-storage or complete zero-Python evidence.

- `a2a_message_oracle.py` derives 31 message/coercion cases from the unmodified
  Python text extractor. Rust rendering and Go admission use the same fixture.
  This covers falsy values, booleans, numbers, nested values, kind/type fallback,
  and Python's control-character whitespace. The real process harness also
  verifies a boolean message, nested context ID, explicit null message fields,
  and a metadata integer greater than JavaScript's exact-integer range.
  Full arbitrary dict-order and error parity remain separate work.

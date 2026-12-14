# Native MCP JSON-RPC hub (`POST /mcp`)

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

**5.0 runtime.** The public Rust gateway serves `/mcp`. The compatibility examples below describe the native port and the archived Python contract used to verify it. [Architecture](ARCHITECTURE.md)

Clients can start with `server/discover` and send the `2026-07-28` version and client capabilities in each request's `params._meta`. HTTP requests mirror the protocol version and method in `Mcp-Protocol-Version` and `Mcp-Method`. Tool calls, prompt lookups, and resource reads also mirror the requested name or URI in `Mcp-Name`. The gateway validates those headers before dispatch. [MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)

`deepseek-gateway::mcp_hub` and `mcp_http` implement full Streamable HTTP (`POST`, `DELETE`, `405` on standalone `GET`, `Accept: text/event-stream` SSE framing, and `MCP-Protocol-Version` negotiation across `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25`, and `2026-07-28`):

- `server/discover` (`2026-07-28`) / `initialize` / `notifications/initialized` / `ping`
- `tools/list` / `tools/call` (local policy-gated tools + bridged `mcp__*` external/stateless tools + bridged `a2a__*` external A2A peers)
- `resources/list` / `resources/templates/list` / `resources/read` (`runtime://capabilities`, `generated://{fileId}`, `stateless://tasks/{taskId}`, `stateless://tasks/{taskId}/logs`)
- `prompts/list` / `prompts/get`
- Read-only interop diagnostics at `GET /api/mcp/interop`

`tools/call` builds the same envelope the chat loop uses and runs
`ToolRoundExecutor::execute_call_sync`. Results are MCP `content` +
`structuredContent` with `isError` when `ok` is not true.

## Remote OAuth access

Configure the gateway with a public HTTPS resource URL ending in `/mcp`. The MCP client discovers the authorization server using either `GET /.well-known/oauth-protected-resource/mcp` or the RFC 9728 root fallback `GET /.well-known/oauth-protected-resource` advertised in its Bearer challenge.

| Environment variable | Value |
| --- | --- |
| `MCP_OAUTH_RESOURCE` | Full public MCP resource URL |
| `MCP_OAUTH_ISSUER` | Authorization server's exact HTTPS issuer identifier |
| `MCP_OAUTH_INTROSPECTION_URL` | HTTPS token introspection endpoint |
| `MCP_OAUTH_CLIENT_ID` | Resource server's introspection client ID |
| `MCP_OAUTH_CLIENT_SECRET` | Resource server's introspection credential |
| `MCP_OAUTH_SCOPE` | Space-separated base required scopes. Defaults to `mcp:access` |
| `MCP_OAUTH_WRITE_SCOPE` | Optional step-up scope required for mutating/non-read-only tools |
| `MCP_OAUTH_STATELESS_SCOPE` | Optional step-up scope required for `mcp__stateless__*` tools |
| `MCP_OAUTH_CACHE_TTL_SECONDS` | Bounded SHA-256 keyed introspection cache TTL (default `30`, `0` disables, max `300`) |
| `MCP_OAUTH_CA_FILE` | Optional PEM certificate bundle for a privately hosted issuer. Introspection trusts the configured roots. Restart the gateway after replacing the bundle. |

The authorization server must report the access token as active and return its issuer, audience, expiry, and scopes. Once OAuth is configured, MCP requests use OAuth access tokens, and step-up scope violations return HTTP `403` with a `WWW-Authenticate: Bearer ..., error="insufficient_scope"` challenge naming the needed scope. Local installations can continue using the gateway's existing token by leaving the OAuth settings unset. [OAuth protected resource metadata](https://www.rfc-editor.org/rfc/rfc9728.html) · [Token introspection](https://www.rfc-editor.org/rfc/rfc7662.html)

## Stateless task service, Elicitation & Sampling

Set `MCP_STATELESS_SERVICE_URL` to the task service's `/mcp` endpoint and set `MCP_STATELESS_SERVICE_TOKEN` to its service credential. Use HTTPS for a remote service or HTTP on loopback. The gateway validates the service identity, exposes its supported tools in both `2026-07-28` and legacy `tools/list` under the `mcp__stateless__` prefix, and exposes durable task snapshots/logs as MCP Resource Templates (`stateless://tasks/{taskId}` and `stateless://tasks/{taskId}/logs`). The gateway applies the Tool Policy to calls and the task service owns the durable Redis state. Supply the existing `idempotencyKey` when starting a test run. [Stateless MCP service](STATELESS_MCP.md)

Set `MCP_STATELESS_SUMMARY_KEY` or `MCP_CONTINUATION_KEY` to a randomly generated 32–64 byte secret to enable BLAKE2b-MAC sealed MCP `2026-07-28` continuations bound to the caller's credential (10-minute TTL):

- **Interactive tool approval (`elicitation/create`)**: When a `2026-07-28` client advertises `capabilities.elicitation.form` and invokes any local or external bridged tool requiring `ToolPolicy` confirmation (`requires_confirmation`), the gateway returns `resultType: "input_required"` with a form prompt bound to `(credential, tool, args_hash)` and executes the tool only after explicit user acceptance.
- **Guided durable test launch (`mcp__stateless__run_guided_test`)**: Collects/confirms test target, filters, timeout, and confirmation via `elicitation/create`, queues an idempotent run on `deepseek-stateless-mcp`, and returns task resource URIs.
- **Grounded log summary (`mcp__stateless__summarize_test_logs`)**: Asks for consent via `elicitation/create` before fetching log excerpts, then asks the client's selected model via `sampling/createMessage` to pick a single line number. Use the same key across gateway replicas serving these tools. [MCP multi-round-trip requests](https://ts.sdk.modelcontextprotocol.io/v2/migration/support-2026-07-28)

The gateway verifies the task ID and signs the broker status and a keyed digest of the approved excerpt. The continuation contains no log text. The model gets up to 16 tokens to select the most informative numbered line. The gateway reads the log again, verifies the original status and digest, and quotes the selected line alongside the broker status. This keeps a model's invented verdict out of the task result. See the [sampling result schema](https://modelcontextprotocol.io/specification/2026-07-28/schema#createmessageresult).

Use `structuredContent.taskStatus` for the status at retrieval. An accepted selection has `summarySource` set to `client_sampling` and a one-based `selectedLine` in the sanitized, non-empty lines sent to the model. An invalid or truncated selection, an oversized quote, or an unavailable or changed excerpt yields only the signed status with `summarySource` set to `task_status` and a reason in `omittedReason`. Start a new request for an updated snapshot. Treat quoted logs as untrusted data.

## Verification

The Linux real-model workflow uses the official MCP TypeScript SDK with a disposable `oidc-provider` issuer over loopback TLS. It exchanges an authorization code with PKCE, verifies issuer and audience binding, then exercises declined consent and accepted consent followed by local GGUF sampling against the Redis-backed task service. The workflow records the SDK and issuer versions in `native-stateless-mcp.json`. [MCP SDK OAuth flow](https://ts.sdk.modelcontextprotocol.io/v2/clients/oauth)

- `mcp_hub::tests::tools_call_runs_python_eval` — `2+2` → `4`
- `mcp_initialize_and_tools_call_are_native` on `POST /mcp`
- `mcp_tools("researcher")` is the three research tools

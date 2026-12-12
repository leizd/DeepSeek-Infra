# Native MCP JSON-RPC hub (`POST /mcp`)

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

**5.0 runtime.** The public Rust gateway serves `/mcp`. The compatibility examples below describe the native port and the archived Python contract used to verify it. [Architecture](ARCHITECTURE.md)

Status: **wired for local tools.** Exact-head CI has not run.

`deepseek-gateway::mcp_hub` implements the Streamable-HTTP JSON-RPC methods
the Python Tool Hub supports:

- `initialize` / `notifications/initialized` / `ping`
- `tools/list` / `tools/call` (policy-gated `dispatch`)
- `resources/list` / `resources/read`
- `prompts/list` / `prompts/get`

`tools/call` builds the same envelope the chat loop uses and runs
`ToolRoundExecutor::execute_call_sync`. Results are MCP `content` +
`structuredContent` with `isError` when `ok` is not true.

## Honest gaps

- External `mcp__*` bridging is **not** a silent success: the hub returns a
  tool error (`external MCP bridging is not wired on the native hub`).
- `runtime://capabilities` is a reduced document (capability name only, not
  the full Python `tool_policy_status` blob).
- In 5.0, the Rust gateway serves the workspace MCP endpoint. The separate [stateless MCP service](STATELESS_MCP.md) provides Redis-backed tasks.

## Verification

- `mcp_hub::tests::tools_call_runs_python_eval` — `2+2` → `4`
- `mcp_initialize_and_tools_call_are_native` on `POST /mcp`
- `mcp_tools("researcher")` is the three research tools

#!/usr/bin/env python3
"""Generate copyable MCP and A2A client config snippets for DeepSeek Infra."""
from __future__ import annotations

import argparse
import json
from typing import Any

DEFAULT_MCP_URL = "http://127.0.0.1:8000/mcp"
DEFAULT_A2A_ORIGIN = "http://127.0.0.1:8000"
SERVER_NAME = "deepseek-infra"
TOKEN_PLACEHOLDER = "<YOUR_LOCAL_TOKEN>"
A2A_METHODS = [
    "SendMessage", "SendStreamingMessage", "GetTask", "CancelTask",
    "SubscribeToTask", "ListTasks", "GetExtendedAgentCard",
]


def authorization_headers(token: str, *, auth_disabled: bool, oauth: bool = False) -> dict[str, str]:
    return {} if (auth_disabled or oauth) else {"Authorization": f"Bearer {token.strip() or TOKEN_PLACEHOLDER}"}


def remote_http_server(
    mcp_url: str, token: str, *, auth_disabled: bool, oauth: bool = False, include_type: bool = False,
) -> dict[str, Any]:
    server: dict[str, Any] = ({"type": "http"} if include_type else {}) | {"url": mcp_url}
    headers = authorization_headers(token, auth_disabled=auth_disabled, oauth=oauth)
    return (server | {"headers": headers}) if headers else server


def stdio_bridge_server(mcp_url: str, token: str, *, auth_disabled: bool) -> dict[str, Any]:
    args = ["-y", "mcp-remote", mcp_url]
    headers = authorization_headers(token, auth_disabled=auth_disabled)
    if headers:
        args.extend(["--header", headers["Authorization"].replace("Bearer ", "Authorization: Bearer ")])
    return {"command": "npx", "args": args}


def generate_config(
    client: str, *, mcp_url: str = DEFAULT_MCP_URL, token: str = "", auth_disabled: bool = False,
    stdio_bridge: bool = False, oauth: bool = False, a2a_origin: str = DEFAULT_A2A_ORIGIN, agent_id: str = "orchestrator",
) -> dict[str, Any]:
    client = client.lower().strip()
    if client in {"langgraph-a2a", "crewai-a2a"}:
        if stdio_bridge:
            raise ValueError("A2A framework configs do not use stdio-bridge")
        base, aid, fw = a2a_origin.rstrip("/"), agent_id.strip() or "orchestrator", client.removesuffix("-a2a")
        return {
            "framework": fw, "protocolVersion": "1.0", "streaming": fw == "langgraph",
            "agentCardUrl": f"{base}/.well-known/agent-card.json",
            "agentDiscoveryUrl": f"{base}/a2a/agents/{aid}/.well-known/agent-card.json",
            "rpcUrl": f"{base}/a2a/agents/{aid}", "methods": list(A2A_METHODS),
            "headers": {"A2A-Version": "1.0", **authorization_headers(token, auth_disabled=auth_disabled)},
        }
    if client not in {"claude", "cursor", "claude-code"}:
        raise ValueError("client must be 'claude', 'cursor', 'claude-code', 'langgraph-a2a', or 'crewai-a2a'")
    if client in {"cursor", "claude-code"} and stdio_bridge:
        raise ValueError("Cursor and Claude Code configs use direct Streamable HTTP in this generator")
    if oauth and stdio_bridge:
        raise ValueError("OAuth discovery requires direct Streamable HTTP without stdio-bridge")
    server = stdio_bridge_server(mcp_url, token, auth_disabled=auth_disabled) if stdio_bridge else remote_http_server(
        mcp_url, token, auth_disabled=auth_disabled, oauth=oauth, include_type=(client == "claude-code"),
    )
    return {"mcpServers": {SERVER_NAME: server}}


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Generate MCP (Claude/Claude Code/Cursor) or A2A (LangGraph/CrewAI) config JSON.")
    p.add_argument("--client", choices=("claude", "cursor", "claude-code", "langgraph-a2a", "crewai-a2a"), required=True)
    p.add_argument("--mcp-url", default=DEFAULT_MCP_URL)
    p.add_argument("--a2a-origin", default=DEFAULT_A2A_ORIGIN)
    p.add_argument("--agent-id", default="orchestrator")
    p.add_argument("--token", default="", help="Local DeepSeek Infra token. Omit to use a placeholder.")
    p.add_argument("--auth-disabled", action="store_true", help="Do not emit Authorization headers.")
    p.add_argument("--oauth", action="store_true", help="Omit static bearer headers for RFC 9728 OAuth 2.1 discovery.")
    p.add_argument("--stdio-bridge", action="store_true", help="Generate a Claude stdio bridge config using npx mcp-remote.")
    return p


def main(argv: list[str] | None = None) -> int:
    a = build_parser().parse_args(argv)
    try:
        cfg = generate_config(
            a.client, mcp_url=a.mcp_url, token=a.token, auth_disabled=bool(a.auth_disabled),
            stdio_bridge=bool(a.stdio_bridge), oauth=bool(a.oauth), a2a_origin=a.a2a_origin, agent_id=a.agent_id,
        )
    except ValueError as exc:
        print(f"config generation failed: {exc}")
        return 1
    print(json.dumps(cfg, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

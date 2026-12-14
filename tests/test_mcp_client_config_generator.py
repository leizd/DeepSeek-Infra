"""Tests for scripts/generate_mcp_client_config.py MCP & A2A client config generation."""

from __future__ import annotations

import json
from scripts import generate_mcp_client_config as gen


def test_claude_and_cursor_legacy_configs_remain_backwards_compatible() -> None:
    claude = gen.generate_config("claude", token="tok-1")
    assert claude == {
        "mcpServers": {
            "deepseek-infra": {
                "url": "http://127.0.0.1:8000/mcp",
                "headers": {"Authorization": "Bearer tok-1"},
            }
        }
    }
    cursor = gen.generate_config("cursor", auth_disabled=True)
    assert cursor == {"mcpServers": {"deepseek-infra": {"url": "http://127.0.0.1:8000/mcp"}}}


def test_claude_code_http_and_oauth_configs() -> None:
    bearer = gen.generate_config("claude-code", token="tok-cc")
    assert bearer["mcpServers"]["deepseek-infra"]["type"] == "http"
    assert bearer["mcpServers"]["deepseek-infra"]["headers"]["Authorization"] == "Bearer tok-cc"

    oauth = gen.generate_config("claude-code", mcp_url="https://gw.example/mcp", oauth=True)
    server = oauth["mcpServers"]["deepseek-infra"]
    assert server["type"] == "http"
    assert server["url"] == "https://gw.example/mcp"
    assert "headers" not in server


def test_langgraph_and_crewai_a2a_v1_configs(capsys) -> None:
    lg = gen.generate_config(
        "langgraph-a2a",
        a2a_origin="https://gw.example",
        agent_id="coder",
        token="tok-a2a",
    )
    assert lg["framework"] == "langgraph"
    assert lg["protocolVersion"] == "1.0"
    assert lg["streaming"] is True
    assert lg["rpcUrl"] == "https://gw.example/a2a/agents/coder"
    assert lg["headers"]["A2A-Version"] == "1.0"
    assert lg["headers"]["Authorization"] == "Bearer tok-a2a"
    assert "ListTasks" in lg["methods"]

    exit_code = gen.main(["--client", "crewai-a2a", "--auth-disabled", "--agent-id", "reasoner"])
    assert exit_code == 0
    crew = json.loads(capsys.readouterr().out)
    assert crew["framework"] == "crewai"
    assert crew["streaming"] is False
    assert "Authorization" not in crew["headers"]
    assert crew["rpcUrl"].endswith("/a2a/agents/reasoner")

"""Exercise the installed framework clients against the disposable native model stack."""

import argparse
import asyncio
from collections.abc import Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import version
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
from typing import Any, TypedDict
from urllib.parse import urlsplit
from uuid import uuid4

import httpx
from a2a.client import Client, ClientConfig, ClientFactory
from a2a.types import AgentCard, GetTaskRequest, Message, Part, Role, SendMessageRequest, TaskState
from crewai.flow.flow import Flow, start
from google.protobuf.json_format import ParseDict
from langgraph.graph import END, START, StateGraph
from pydantic import BaseModel


QUESTION = "What is the capital of France? Reply with the city name only."
CLAUDE_TOOL = "mcp__deepseek-runtime__read_file_chunk"
TOOL_USE_ID = "toolu_native_file_probe"
FILE_QUOTE = "blocks changed after the previous backup"


class Result(TypedDict):
    taskId: str
    answer: str


class GraphState(TypedDict, total=False):
    question: str
    evidence: Result


class CrewState(BaseModel):
    question: str = ""


async def run_task(client: Client, question: str) -> Result:
    request = SendMessageRequest(message=Message(
        message_id=str(uuid4()), role=Role.ROLE_USER, parts=[Part(text=question)],
    ))
    task_id = ""
    async for event in client.send_message(request):
        if event.HasField("task"):
            task_id = event.task.id
    if not task_id:
        raise ValueError("The A2A client did not receive a durable task ID")
    task = await client.get_task(GetTaskRequest(id=task_id))
    if task.id != task_id or task.status.state != TaskState.TASK_STATE_COMPLETED:
        raise ValueError("The Go task store did not return a completed task")
    answer = "".join(part.text for artifact in task.artifacts for part in artifact.parts)
    if not re.search(r"\bParis\b", answer, re.IGNORECASE):
        raise ValueError("The local reasoner did not answer the framework's request")
    return {"taskId": task_id, "answer": answer}


async def verify_a2a_v1_extensions(http: httpx.AsyncClient, origin: str) -> dict[str, Any]:
    alias_card = await http.get(f"{origin}/.well-known/agent.json")
    alias_card.raise_for_status()
    if alias_card.headers.get("a2a-version") != "1.0":
        raise ValueError("Legacy /.well-known/agent.json alias did not echo A2A-Version: 1.0")

    per_agent_card = await http.get(f"{origin}/a2a/agents/reasoner/.well-known/agent-card.json")
    per_agent_card.raise_for_status()
    if per_agent_card.headers.get("a2a-version") != "1.0":
        raise ValueError("Per-agent card route did not echo A2A-Version: 1.0")
    reasoner_card = per_agent_card.json()
    if not any(item.get("url") == f"{origin}/a2a/agents/reasoner" for item in reasoner_card.get("supportedInterfaces", [])):
        raise ValueError("Per-agent reasoner card did not advertise its JSONRPC interface")

    ext_resp = await http.post(
        f"{origin}/a2a/agents/reasoner",
        json={"jsonrpc": "2.0", "id": "ext-card-1", "method": "GetExtendedAgentCard"},
    )
    ext_resp.raise_for_status()
    ext_payload = ext_resp.json()
    if "error" in ext_payload or not ext_payload.get("result", {}).get("supportedInterfaces"):
        raise ValueError(f"GetExtendedAgentCard failed: {ext_payload}")

    context_id = f"ctx-native-{uuid4().hex[:12]}"
    turn1_resp = await http.post(
        f"{origin}/a2a/agents/reasoner",
        json={
            "jsonrpc": "2.0",
            "id": "turn-1",
            "method": "SendMessage",
            "params": {
                "message": {
                    "role": "ROLE_USER",
                    "messageId": f"msg-{uuid4().hex[:12]}",
                    "contextId": context_id,
                    "parts": [
                        {"text": "The project codename is CEDAR. Reply with the word CEDAR only."},
                        {"data": {"codename": "CEDAR", "turn": 1}},
                    ],
                },
                "configuration": {"returnImmediately": False},
            },
        },
    )
    turn1_resp.raise_for_status()
    turn1_task = turn1_resp.json().get("result", {}).get("task", {})
    turn1_id = turn1_task.get("id", "")
    if not turn1_id or turn1_task.get("status", {}).get("state") != "TASK_STATE_COMPLETED":
        raise ValueError(f"A2A v1 structured-data turn 1 did not complete: {turn1_resp.json()}")
    turn1_answer = "".join(
        part.get("text", "")
        for artifact in turn1_task.get("artifacts", [])
        for part in artifact.get("parts", [])
    )
    if not re.search(r"\bCEDAR\b", turn1_answer, re.IGNORECASE):
        raise ValueError(f"A2A v1 turn 1 answer did not contain CEDAR: {turn1_answer!r}")

    turn2_resp = await http.post(
        f"{origin}/a2a/agents/reasoner",
        json={
            "jsonrpc": "2.0",
            "id": "turn-2",
            "method": "SendMessage",
            "params": {
                "message": {
                    "role": "ROLE_USER",
                    "messageId": f"msg-{uuid4().hex[:12]}",
                    "contextId": context_id,
                    "parts": [{"text": "Repeat the project codename from our conversation. Reply with the codename only."}],
                },
                "configuration": {"returnImmediately": False},
            },
        },
    )
    turn2_resp.raise_for_status()
    turn2_task = turn2_resp.json().get("result", {}).get("task", {})
    turn2_id = turn2_task.get("id", "")
    if not turn2_id or turn2_task.get("status", {}).get("state") != "TASK_STATE_COMPLETED":
        raise ValueError(f"A2A v1 multi-turn turn 2 did not complete: {turn2_resp.json()}")
    turn2_answer = "".join(
        part.get("text", "")
        for artifact in turn2_task.get("artifacts", [])
        for part in artifact.get("parts", [])
    )
    if not re.search(r"\bCEDAR\b", turn2_answer, re.IGNORECASE):
        raise ValueError(f"A2A v1 multi-turn continuity lost codename CEDAR: {turn2_answer!r}")

    list_resp = await http.post(
        f"{origin}/a2a/agents/reasoner",
        json={
            "jsonrpc": "2.0",
            "id": "list-1",
            "method": "ListTasks",
            "params": {"pageSize": 20, "contextId": context_id},
        },
    )
    list_resp.raise_for_status()
    listed_tasks = list_resp.json().get("result", {}).get("tasks", [])
    listed_ids = {task.get("id") for task in listed_tasks}
    if {turn1_id, turn2_id} - listed_ids:
        raise ValueError(f"ListTasks(contextId={context_id}) missed expected tasks: {listed_ids}")

    return {
        "discoveryAliasesVerified": True,
        "extendedAgentCardVerified": True,
        "structuredDataPartVerified": True,
        "multiTurnContextVerified": True,
        "listTasksVerified": True,
        "contextId": context_id,
        "taskIds": [turn1_id, turn2_id],
    }


async def run_frameworks(origin: str, credential: str) -> dict[str, Any]:
    headers = {"Authorization": f"Bearer {credential}", "A2A-Version": "1.0"}
    async with httpx.AsyncClient(headers=headers, trust_env=False, timeout=90) as http:
        discovered = await http.get(f"{origin}/a2a/agents")
        discovered.raise_for_status()
        cards = discovered.json()["agents"]
        interface = {"url": f"{origin}/a2a/agents/reasoner", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}
        candidate = next((card for card in cards if card["supportedInterfaces"] == [interface]), None)
        if candidate is None:
            raise ValueError("A2A discovery did not advertise the local reasoner")
        card = ParseDict(candidate, AgentCard())
        streaming = ClientFactory(ClientConfig(httpx_client=http, streaming=True)).create(card)
        blocking = ClientFactory(ClientConfig(httpx_client=http, streaming=False)).create(card)

        async def send_from_graph(state: GraphState) -> GraphState:
            return {"evidence": await run_task(streaming, state["question"])}

        graph = StateGraph(GraphState)
        graph.add_node("reasoner", send_from_graph)
        graph.add_edge(START, "reasoner")
        graph.add_edge("reasoner", END)
        graph_result = await graph.compile().ainvoke({"question": QUESTION})

        class ReasonerFlow(Flow[CrewState]):
            @start()
            async def ask(self) -> Result:
                return await run_task(blocking, self.state.question)

        crew_result = await ReasonerFlow().kickoff_async(inputs={"question": QUESTION})
        if graph_result["evidence"]["taskId"] == crew_result["taskId"]:
            raise ValueError("Framework requests unexpectedly share an A2A task")
        a2a_extensions = await verify_a2a_v1_extensions(http, origin)
        return {"langgraph": graph_result["evidence"], "crewai": crew_result, "a2aV1Extensions": a2a_extensions}


@contextmanager
def claude_messages_fixture(file_id: str) -> Iterator[tuple[str, list[bool]]]:
    received: list[bool] = []

    class Messages(BaseHTTPRequestHandler):
        def log_message(self, _format: str, *args: object) -> None:
            pass

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            if self.path.split("?", 1)[0] != "/v1/messages" or not 0 < length <= 2_000_000:
                self.send_error(400)
                return
            request = json.loads(self.rfile.read(length))
            results = [
                block for message in request["messages"]
                for block in message["content"] if isinstance(block, dict)
                and block.get("type") == "tool_result" and block.get("tool_use_id") == TOOL_USE_ID
            ]
            content: dict[str, Any]
            if results:
                matched = not results[0].get("is_error") and FILE_QUOTE in json.dumps(results[0]["content"])
                received.append(matched)
                finish = "end_turn"
                content = {"type": "text", "text": "MCP read verified" if matched else "Unexpected MCP file result"}
            elif any(tool.get("name") == CLAUDE_TOOL for tool in request.get("tools", [])):
                finish = "tool_use"
                content = {"type": "tool_use", "id": TOOL_USE_ID, "name": CLAUDE_TOOL, "input": {"fileId": file_id, "chunkIndex": 1}}
            else:
                self.send_error(400, "Claude Code did not offer the native file tool")
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()

            def emit(kind: str, **data: Any) -> None:
                self.wfile.write(f"event: {kind}\ndata: {json.dumps(dict(type=kind, **data))}\n\n".encode())

            message = {"type": "message", "id": "msg_native_probe", "model": request["model"], "role": "assistant",
                       "content": [], "stop_reason": None, "stop_sequence": None,
                       "usage": {"input_tokens": 10, "output_tokens": 1}}
            emit("message_start", message=message)
            if finish == "tool_use":
                emit("content_block_start", index=0, content_block={**content, "input": {}})
                emit("content_block_delta", index=0, delta={"type": "input_json_delta", "partial_json": json.dumps(content["input"])})
            else:
                emit("content_block_start", index=0, content_block={"type": "text", "text": ""})
                emit("content_block_delta", index=0, delta={"type": "text_delta", "text": content["text"]})
            emit("content_block_stop", index=0)
            emit("message_delta", delta={"stop_reason": finish, "stop_sequence": None}, usage={"output_tokens": 8})
            emit("message_stop")

    with ThreadingHTTPServer(("127.0.0.1", 0), Messages) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", received
        finally:
            server.shutdown()
            thread.join()


def verify_claude(executable: Path, origin: str, credential: str, file_id: str) -> dict[str, str | bool]:
    with TemporaryDirectory(prefix="native-ai-claude-") as directory:
        env = {
            "PATH": os.environ["PATH"], "CLAUDE_CONFIG_DIR": directory,
            "DISABLE_TELEMETRY": "1", "DISABLE_NONESSENTIAL_MODEL_CALLS": "1",
            "DISABLE_AUTOUPDATER": "1", "NO_COLOR": "1",
            "DEEPSEEK_CLIENT_TEST_TOKEN": credential,
        }
        if os.name == "nt":
            for key in ("SYSTEMROOT", "TEMP", "TMP", "USERPROFILE", "APPDATA", "LOCALAPPDATA"):
                if key in os.environ:
                    env[key] = os.environ[key]

        def claude(*arguments: str) -> str:
            result = subprocess.run(
                [str(executable), *arguments], cwd=directory, env=env,
                capture_output=True, encoding="utf-8", timeout=90,
            )
            if result.returncode:
                detail = (result.stderr or result.stdout).replace(credential, "[token]").strip()[-1200:]
                raise ValueError(f"Claude Code exited with status {result.returncode}. {detail}")
            return result.stdout

        config = {"type": "http", "url": f"{origin}/mcp",
                  "headers": {"Authorization": "Bearer ${DEEPSEEK_CLIENT_TEST_TOKEN}"}}
        claude("mcp", "add-json", "deepseek-runtime", json.dumps(config), "--scope", "local")
        listing = claude("mcp", "list")
        if not re.search(r"^deepseek-runtime: .*✓ Connected\s*$", listing, re.MULTILINE):
            detail = listing.replace(credential, "[token]").strip()[-1200:]
            raise ValueError(f"Claude Code did not connect to the native MCP endpoint. {detail}")
        client_version = claude("--version").strip()
        with claude_messages_fixture(file_id) as (model_origin, received):
            env.update(ANTHROPIC_BASE_URL=model_origin, ANTHROPIC_API_KEY="local-fixture", ENABLE_TOOL_SEARCH="false")
            answer = claude("--print", "Read the fixture file using the DeepSeek MCP tool.", "--model", "sonnet",
                            "--strict-mcp-config", "--mcp-config", json.dumps({"mcpServers": {"deepseek-runtime": config}}),
                            "--tools", "", "--allowedTools", CLAUDE_TOOL, "--max-turns", "3")
            if received != [True] or "MCP read verified" not in answer:
                raise ValueError("Claude Code did not return the actual native file content to the loopback Messages fixture")
        return {"version": client_version, "mcpConnected": True, "nativeFileToolVerified": True, "modelEndpoint": "loopback-fixture"}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--origin", required=True)
    parser.add_argument("--claude", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--file-id", required=True)
    args = parser.parse_args()
    origin = args.origin.rstrip("/")
    if not re.fullmatch(r"http://127\.0\.0\.1:[0-9]+", origin) or not urlsplit(origin).port:
        parser.error("A disposable HTTP loopback origin is required")
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("A full source revision is required")
    credential = os.environ["DEEPSEEK_CLIENT_TEST_TOKEN"]
    cases = asyncio.run(run_frameworks(origin, credential))
    report = {
        "testedRevision": args.revision, "a2aVersion": "1.0", "a2aSdkVersion": version("a2a-sdk"),
        "langgraph": {"version": version("langgraph"), **cases["langgraph"]},
        "crewai": {"version": version("crewai"), **cases["crewai"]},
        "a2aV1Extensions": cases["a2aV1Extensions"],
        "claudeCode": verify_claude(args.claude, origin, os.environ.get("DEEPSEEK_MCP_TEST_TOKEN", credential), args.file_id),
    }
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()

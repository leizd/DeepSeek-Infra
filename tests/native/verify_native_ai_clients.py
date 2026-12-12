"""Exercise the installed framework clients against the disposable native model stack."""

import argparse
import asyncio
from importlib.metadata import version
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory
from typing import TypedDict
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


async def run_frameworks(origin: str, credential: str) -> dict[str, Result]:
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
        return {"langgraph": graph_result["evidence"], "crewai": crew_result}


def verify_claude(executable: Path, origin: str, credential: str) -> str:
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
        return claude("--version").strip()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--origin", required=True)
    parser.add_argument("--claude", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--revision", required=True)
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
        "claudeCode": {"version": verify_claude(args.claude, origin, credential), "mcpConnected": True},
    }
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()

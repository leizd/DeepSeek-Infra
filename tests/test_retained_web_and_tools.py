"""Retained server, RAG, and agent checks separated from the old backup tests."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import Any

from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse
from fastapi.testclient import TestClient
import pytest

from deepseek_infra.core.errors import AppError
from deepseek_infra.infra.rag import files
from deepseek_infra.web import server
from deepseek_infra.web.routes.edge import EdgeRouteDeps, create_edge_router
from deepseek_infra.web.routes.rag import RagRouteDeps, create_rag_router


def _make_test_app() -> FastAPI:
    app = FastAPI()

    @app.exception_handler(AppError)
    async def _app_error_handler(_request: Request, exc: AppError) -> JSONResponse:
        code_val = exc.code.value if hasattr(exc.code, "value") else str(exc.code)
        return JSONResponse(
            status_code=exc.status,
            content={"error": {"code": code_val, "message": str(exc)}},
        )

    return app


def test_rag_router_comprehensive(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("deepseek_infra.web.routes.rag.require_api_auth", lambda _req: None)
    deps = RagRouteDeps(
        rebuild_local_rag_index=lambda: {"reindexed": True},
        verify_local_rag_citation=lambda item_id, snippet: {"valid": True, "itemId": item_id},
        evaluate_local_rag_recall=lambda cases, k: {"score": 1.0, "k": k, "count": len(cases)},
    )
    app = _make_test_app()
    app.include_router(create_rag_router(deps))
    client = TestClient(app, raise_server_exceptions=False)

    # Reindex valid
    res1 = client.post("/api/rag/reindex", json={"action": "reindex"})
    assert res1.status_code == 200
    assert res1.json()["reindexed"] is True

    # Reindex invalid action
    res2 = client.post("/api/rag/reindex", json={"action": "invalid_action"})
    assert res2.status_code == 400

    # Verify citation valid
    res3 = client.post("/api/rag/verify-citation", json={"itemId": "item-1", "snippet": "abc"})
    assert res3.status_code == 200

    # Verify citation invalid
    res4 = client.post("/api/rag/verify-citation", json={"itemId": "", "snippet": "abc"})
    assert res4.status_code == 400

    # Eval valid
    res5 = client.post("/api/rag/eval", json={"cases": [{"q": "1"}], "k": 3})
    assert res5.status_code == 200

    # Eval invalid
    res6 = client.post("/api/rag/eval", json={"cases": "not-a-list"})
    assert res6.status_code == 400


def test_edge_router_coverage(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("deepseek_infra.web.routes.edge.require_api_auth", lambda _req: None)
    app = _make_test_app()
    deps = EdgeRouteDeps(
        edge_unload=lambda: {"unloaded": True},
        edge_route_preview=lambda payload: {"preview": payload},
    )
    app.include_router(create_edge_router(deps))
    client = TestClient(app, raise_server_exceptions=False)

    res1 = client.post("/api/edge/reload", json={"action": "unload"})
    assert res1.status_code == 200

    res2 = client.post("/api/edge/reload", json={"action": "bad-action"})
    assert res2.status_code == 400

    res3 = client.post("/api/edge/route-preview", json={"prompt": "hello"})
    assert res3.status_code == 200


def test_server_routes_and_auth_redirect(tmp_settings: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from deepseek_infra.web.server import create_app, handle_auth_token_redirect

    # Auth redirect tests
    import dataclasses
    from deepseek_infra.core.config import settings
    new_auth = dataclasses.replace(settings.auth, enabled=True, token="secret-token")
    new_settings = dataclasses.replace(settings, auth=new_auth)
    monkeypatch.setattr("deepseek_infra.web.server.settings", new_settings)
    monkeypatch.setattr("deepseek_infra.web.http_utils.settings", new_settings)

    # Invalid token -> 401
    class DummyURL:
        path = "/"

    class DummyRequest:
        url = DummyURL()
        query_params = {"token": "wrong-token"}

    r_bad = handle_auth_token_redirect(DummyRequest())  # type: ignore[arg-type]
    assert r_bad is not None
    assert r_bad.status_code == 401

    # Valid token redirect -> 302
    class DummyValidRequest:
        url = DummyURL()
        query_params = {"token": "secret-token"}

    r_ok = handle_auth_token_redirect(DummyValidRequest())  # type: ignore[arg-type]
    assert r_ok is not None
    assert r_ok.status_code == 302

    # Server API routes
    monkeypatch.setattr("deepseek_infra.web.http_utils.require_api_auth", lambda _req: None)
    monkeypatch.setattr("deepseek_infra.web.server.require_api_auth", lambda _req: None)
    monkeypatch.setattr("deepseek_infra.web.server.save_generated_file_to_downloads", lambda _id, filename="": {"path": "/downloads/f.txt"})
    monkeypatch.setattr("deepseek_infra.web.server.fetch_url", lambda _u: {"title": "Page", "text": "Content"})
    monkeypatch.setattr("deepseek_infra.web.server.reminder_action", lambda _p: {"action": "ok"})
    monkeypatch.setattr("deepseek_infra.web.server.due_reminders", lambda: [{"reminderId": "r1"}])
    monkeypatch.setattr("deepseek_infra.web.server.file_reader_window", lambda _f, **_k: {"chunks": []})
    monkeypatch.setattr("deepseek_infra.web.server.file_page_text", lambda _f, **_k: {"text": "page1"})
    monkeypatch.setattr("deepseek_infra.web.server.compress_context_payload", lambda _p: {"compressed": True})
    monkeypatch.setattr("deepseek_infra.web.server.preflight_deepseek_payload", lambda _p: None)
    monkeypatch.setattr("deepseek_infra.web.server.create_agent_run", lambda _p, **_k: {"runId": "run-1", "phase": "running"})
    monkeypatch.setattr("deepseek_infra.web.server.agent_run_registry.ensure_started", lambda *_a, **_k: None)

    app = create_app()
    client = TestClient(app, raise_server_exceptions=False)

    # download-save
    assert client.post("/api/download-save", json={"id": "file-1", "filename": "file.txt"}).status_code == 200

    # fetch-url
    assert client.post("/api/fetch-url", json={"url": "http://example.com"}).status_code == 200

    # reminders
    assert client.post("/api/reminders", json={"action": "list"}).status_code == 200

    # reminders due
    assert client.post("/api/reminders/due", json={}).status_code == 200

    # file-reader
    assert client.post("/api/file-reader", json={"fileId": "fid"}).status_code == 200

    # file-page-text
    assert client.post("/api/file-page-text", json={"fileId": "fid", "page": 1}).status_code == 200

    # compress-context
    assert client.post("/api/compress-context", json={"messages": []}).status_code == 200

    # metrics
    assert client.get("/metrics").status_code == 200

    # agent-runs create invalid payload
    assert client.post("/api/agent-runs", json={"payload": "not-a-dict"}).status_code == 400

    # agent-runs create valid
    assert (
        client.post(
            "/api/agent-runs",
            json={"payload": {"model": "test"}, "confirmPlan": True, "agentPreset": "full"},
        ).status_code
        == 201
    )

    # share-target
    monkeypatch.setattr("deepseek_infra.web.server.require_allowed_host", lambda _req: None)
    monkeypatch.setattr("deepseek_infra.web.server.store_share_target_payload", lambda _p: "share-123")
    r_share = client.post(
        "/share-target",
        files={"title": (None, "Shared Title"), "text": (None, "Some text"), "url": (None, "http://example.com")},
        follow_redirects=False,
    )
    assert r_share.status_code == 303


def test_emit_cascade_as_stream(monkeypatch: pytest.MonkeyPatch) -> None:
    from deepseek_infra.web.server import emit_cascade_as_stream

    monkeypatch.setattr(
        "deepseek_infra.web.server.call_deepseek_cascade",
        lambda _p: {"id": "c1", "content": "hello", "reasoning": "thought", "usage": {"tokens": 10}},
    )
    events: list[dict[str, Any]] = []
    emit_cascade_as_stream({}, events.append)
    assert len(events) == 3
    assert events[0]["type"] == "reasoning"
    assert events[1]["type"] == "content"
    assert events[2]["type"] == "done"


def test_server_additional_edge_cases(tmp_settings: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from deepseek_infra.web.server import create_app

    monkeypatch.setattr("deepseek_infra.web.http_utils.require_api_auth", lambda _req: None)
    monkeypatch.setattr("deepseek_infra.web.server.require_api_auth", lambda _req: None)
    monkeypatch.setattr("deepseek_infra.web.server.load_cached_file", lambda *_a, **_k: {"name": "f.txt", "chunks": [{"index": 0, "text": "chunk0"}]})
    monkeypatch.setattr("deepseek_infra.web.server.load_agent_run", lambda _r: {"status": "awaiting_plan", "requestPayload": {}})
    monkeypatch.setattr("deepseek_infra.web.server.public_agent_run", lambda r: r)
    monkeypatch.setattr("deepseek_infra.web.server.agent_run_registry.ensure_started", lambda *_a, **_k: True)
    monkeypatch.setattr("deepseek_infra.web.server.preflight_deepseek_payload", lambda _p: None)
    monkeypatch.setattr("deepseek_infra.web.server.agent_run_events_after", lambda _r, _a: [])
    monkeypatch.setattr("deepseek_infra.web.server.agent_run_event_stream", lambda _r, _a: iter([b"event: data\n\n"]))

    app = create_app()
    client = TestClient(app, raise_server_exceptions=False)

    # 404 handler for /api/unknown
    res_404 = client.get("/api/unknown-endpoint-xyz")
    assert res_404.status_code == 404

    # file-chunk invalid
    res_fc_bad = client.post("/api/file-chunk", json={"chunkIndex": "bad"})
    assert res_fc_bad.status_code == 400

    # file-chunk valid
    res_fc_ok = client.post("/api/file-chunk", json={"chunkIndex": 0, "fileId": "fid"})
    assert res_fc_ok.status_code == 200

    # file-chunk out of bounds index
    assert client.post("/api/file-chunk", json={"chunkIndex": 10, "fileId": "fid"}).status_code == 404

    # auth logout
    assert client.post("/api/auth/logout").status_code == 200

    # healthz & readyz
    assert client.get("/healthz").status_code == 200
    assert client.get("/readyz").status_code == 200

    # agent-runs action plan
    assert client.post("/api/agent-runs/run-1/plan", json={"plan": []}).status_code == 200

    # agent-runs detail, events, stream
    assert client.get("/api/agent-runs/run-1").status_code == 200
    assert client.get("/api/agent-runs/run-1/events").status_code == 200
    assert client.get("/api/agent-runs/run-1/stream").status_code == 200

    # agent-runs action rerun & resume
    monkeypatch.setattr("deepseek_infra.web.server.load_agent_run", lambda _r: {"status": "failed", "requestPayload": {}})
    assert client.post("/api/agent-runs/run-1/rerun", json={"agentId": "a1"}).status_code == 200
    assert client.post("/api/agent-runs/run-1/resume", json={}).status_code == 200

    # agent-runs invalid action
    assert client.post("/api/agent-runs/run-1/invalid-action", json={}).status_code == 404


def test_server_multipart_edge_cases() -> None:
    from deepseek_infra.web.server import read_multipart_form

    class DummyReq:
        def __init__(self, headers: dict[str, str], body: bytes = b""):
            self.headers = headers
            self._body = body

        async def body(self) -> bytes:
            return self._body

    # missing multipart in content-type
    with pytest.raises(AppError) as exc1:
        asyncio.run(read_multipart_form(DummyReq({"Content-Type": "application/json"})))  # type: ignore[arg-type]
    assert "Expected multipart/form-data" in str(exc1.value)

    # empty content length
    with pytest.raises(AppError) as exc2:
        asyncio.run(read_multipart_form(DummyReq({"Content-Type": "multipart/form-data; boundary=xyz", "Content-Length": "0"})))  # type: ignore[arg-type]
    assert "Upload body is empty" in str(exc2.value)

    # boundary missing
    with pytest.raises(AppError) as exc3:
        asyncio.run(read_multipart_form(DummyReq({"Content-Type": "multipart/form-data", "Content-Length": "10"})))  # type: ignore[arg-type]
    assert "not multipart/form-data" in str(exc3.value)


def test_server_bind_socket_helpers() -> None:
    from deepseek_infra.web.server import open_bind_socket
    sock = open_bind_socket("127.0.0.1", 0)
    assert sock is not None
    port = sock.getsockname()[1]
    assert port > 0
    sock.close()


def test_rag_files_helpers(tmp_settings: Path) -> None:
    # 1. File type detection
    assert files.is_image_file(".png", "image/png") is True
    assert files.is_image_file(".txt", "text/plain") is False

    assert files.is_text_file(".py", "text/x-python", b"print('hi')") is True
    assert files.is_text_file(".bin", "application/octet-stream", b"\x00\x01\x02") is False

    # 2. Text file decoding and html extraction
    assert files.decode_text_file(b"Hello world") == "Hello world"
    html_sample = b"<html><head><title>Test</title></head><body><h1>Heading</h1><p>Paragraph text</p></body></html>"
    extracted_html = files.extract_html_text(html_sample)
    assert "Heading" in extracted_html
    assert "Paragraph text" in extracted_html

    # 3. Query classification and scoring
    assert files.is_broad_file_query("总结一下这篇文档") is True
    assert files.is_broad_file_query("x") is False

    score = files.hybrid_chunk_score({"text": "DeepSeek infrastructure"}, "DeepSeek infrastructure", ["deepseek"], "deepseek")
    assert score > 0

    # 4. Chunk locator formatting
    loc = files.format_chunk_locator({}, 0, 5, 0, 100)
    assert "0/5" in loc

    # 5. Project file cache directory
    p_dir = files.project_file_cache_dir("proj_123")
    assert "proj_123" in str(p_dir) or "projects" in str(p_dir)

    # 6. Reader validations
    assert files._reader_positive_int(10, "bad int", default=1) == 10
    assert files._reader_positive_int(None, "bad int", default=5) == 5
    with pytest.raises(AppError):
        files._reader_positive_int("not_a_number", "bad int", default=1)

    assert files._reader_scale_float(2.0, "bad float", default=1.0) == 2.0
    assert files._reader_scale_float(None, "bad float", default=1.5) == 1.5
    with pytest.raises(AppError):
        files._reader_scale_float("not_a_float", "bad float", default=1.0)

    # 7. Normalized page texts
    page_texts = [{"page": 1, "text": "Page 1 content"}, {"page": 2, "text": "Page 2 content"}]
    norm = files.normalized_page_texts(page_texts)
    assert len(norm) == 2
    assert files.page_text_for_index(norm, 1) == "Page 1 content"
    assert files.page_text_for_index(norm, 99) == ""


def test_server_multipart_validation(tmp_settings: Path) -> None:
    # 1. Non-module candidate
    assert server.multipart_module_issue(None) is not None
    assert server.supported_multipart_module(None) is False

    # 2. Object missing required methods
    class FakeIncomplete:
        pass

    assert "missing callable" in str(server.multipart_module_issue(FakeIncomplete()))

    # 3. Object with bad signature
    class FakeBadSig:
        def parse_options_header(self) -> None:
            pass

        def MultipartParser(self, a: int) -> None:
            pass

    assert "missing parameters" in str(server.multipart_module_issue(FakeBadSig()))


def test_agent_state_edge_cases() -> None:
    from deepseek_infra.infra.agent_runtime import agent_state

    # _usage_int
    assert agent_state._usage_int({"prompt_tokens": "invalid_num"}, "prompt_tokens") == 0
    assert agent_state._usage_int({"prompt_tokens": "-5"}, "prompt_tokens") == 0
    assert agent_state._usage_int({"promptTokens": "42"}, "prompt_tokens", "promptTokens") == 42

    # _plan_dependencies with invalid items
    deps = agent_state._plan_dependencies([None, 123, {"no_id": True}, {"id": "n1", "depends_on": ["n0", ""]}])
    assert deps == {"n1": {"n0"}}

    # incomplete_plan_nodes and completed_node_ids
    plan = [None, "str_item", {"no_id": 1}, {"id": "n1"}, {"id": "n2"}]
    nodes = {"n1": {"state": "succeeded"}, "n2": {"state": "failed"}}
    assert agent_state.incomplete_plan_nodes(plan, nodes) == [{"id": "n2"}]
    assert agent_state.completed_node_ids(plan, nodes) == ["n1"]

    plan_test = [{"id": "n1"}, {"id": "n2", "depends_on": ["n1"]}]
    events = [
        {"type": "agent", "phase": "planning", "status": "running"},
        {"type": "agent_reset", "phase": "planning"},
        {"type": "agent_output", "phase": "n1", "output": {"failed": False, "duration_ms": 100, "usage": {"prompt_tokens": 10}}},
        {"type": "run_status", "status": "cancelled"},
    ]
    replayed = agent_state.reduce_node_states(plan_test, events)
    assert replayed["n1"]["state"] == "succeeded"
    assert replayed["n2"]["state"] == "cancelled"


def test_browser_actions_edge_cases() -> None:
    from deepseek_infra.infra.browser import actions as browser_actions

    st = browser_actions.browser_status()
    assert isinstance(st, dict)
    assert st["engine"] == "playwright"

    assert browser_actions._int("invalid", default=99) == 99
    assert browser_actions._int(42, default=0) == 42

    assert browser_actions._optional_bool(None) is None
    assert browser_actions._optional_bool("true") is True
    assert browser_actions._optional_bool(False) is False

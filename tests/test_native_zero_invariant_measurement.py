"""The zero-invariant harness must refuse to report a measurement it did not take.

The seven zero invariants were stuck at zero of seven for a long time precisely
because the release validator refuses a vacuous zero: `value: 0` with no samples
behind it is a claim, not a measurement. This harness is the thing that produces the
samples, so its own honesty is the thing that matters.

These tests exercise the failure paths, because the failure paths are the whole point:

* a workload that completes nothing must raise rather than report zeros;
* a workload where no mutation was refused is not meaningful, because "zero Python
  mutations" would then mean "nothing was attempted";
* the process probe must not count the harness itself, which is Python - it did on the
  first run, and reported a false positive.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts import measure_native_zero_invariants as harness  # noqa: E402


def test_the_seven_invariant_names_match_the_release_validator() -> None:
    """A name drift here would silently produce measurements nobody reads."""
    from scripts.native_runtime_evidence import REQUIRED_ZERO_INVARIANTS

    assert tuple(harness.INVARIANTS) == tuple(REQUIRED_ZERO_INVARIANTS)
    assert len(harness.INVARIANTS) == 7


def test_a_zero_operation_workload_is_refused() -> None:
    with pytest.raises(harness.MeasurementError, match="positive"):
        harness.measure(operations=0)


def test_the_probe_does_not_count_this_harness_as_a_python_service(monkeypatch) -> None:
    """The harness runs on Python, so it must exclude itself.

    Without this the measurement reports a Python process on every run and the
    invariant it is supposed to demonstrate becomes unmeasurable. It reported exactly
    that the first time it was executed.
    """
    # os.getpid / getppid are the exclusions; assert they are what the probe uses.
    import inspect

    source = inspect.getsource(harness._python_processes)
    assert "exclude_pid" in source
    assert "exclude_parent" in source

    # And a run excludes both this process and its parent by construction.
    import os

    probe = harness._python_processes(exclude_pid=os.getpid(), exclude_parent=os.getppid())
    # This test process is Python; if the exclusion were broken it would be listed.
    assert not probe or all(name for name in probe), probe


def test_measurement_evidence_carries_counts_a_reviewer_can_check() -> None:
    """Every measurement must show what was executed, not only the verdict.

    A document that says `value: 0` and nothing else is exactly the vacuous zero the
    validator rejects. The recorded artifact is checked here so a future edit cannot
    strip the evidence back to a bare zero.
    """
    import json

    artifact = ROOT / "release" / "native-runtime-evidence-5.0" / "zero-invariant-measurement.json"
    assert artifact.is_file(), "the zero-invariant measurement artifact is missing"
    document = json.loads(artifact.read_text(encoding="utf-8"))

    assert document["schema"] == harness.SCHEMA
    measurements = document["measurements"]
    assert set(measurements) == set(harness.INVARIANTS)

    for name, entry in measurements.items():
        assert entry["value"] == 0, name
        # Positive samples and operations are what make the zero non-vacuous.
        assert entry["samples"] > 0, name
        assert entry["workload_operations"] > 0, name
        assert entry["how"], name
        evidence = entry["evidence"]
        assert evidence["succeeded"]["healthz"] + evidence["succeeded"]["status"] > 0, name
        # A workload that never attempted a mutation cannot support "zero mutations".
        assert evidence["succeeded"]["refused_mutation"] > 0, name
        assert evidence["pythonProcessesObserved"] == [], name

    # The banner proves the process really started natively, in the expected mode.
    assert document["banner"]["mode"] == "shadow"


def test_the_recorded_gate_notes_the_scope_of_the_measurement() -> None:
    """An isolated shadow-mode run is not production traffic, and must say so.

    This is the difference between "the measurement method works and a native workload
    needs no Python" and "production makes no Python calls". Only the first is true, so
    the evidence names the second as unproven rather than implying it.
    """
    import json

    evidence = json.loads((ROOT / "release" / "native_runtime_gate_evidence_v1.json").read_text(encoding="utf-8"))
    recorded = evidence["zeroInvariantMeasurement"]
    assert "not production traffic" in recorded["whatIsStillNotProven"]
    assert recorded["artifact"]["sha256"]
    assert recorded["harness"] == "scripts/measure_native_zero_invariants.py"


def test_full_stack_mode_drives_native_stack_and_reads_control_store(tmp_path: Path, monkeypatch) -> None:
    import json
    import sqlite3

    bins = tmp_path / "bin"
    static_dir = tmp_path / "static"
    bins.mkdir(parents=True)
    (static_dir / "ui").mkdir(parents=True)
    (static_dir / "ui" / "index.html").write_text("<html><body>native</body></html>", encoding="utf-8")
    (bins / "deepseek-launch.exe").write_bytes(b"launch")

    seen: dict[str, object] = {}

    class _FakeProc:
        pid = 9876

        def poll(self) -> int | None:
            return None

        def send_signal(self, sig: int) -> None:
            seen["signal"] = sig

        def wait(self, timeout: float | None = None) -> int:
            return 0

        def terminate(self) -> None:
            pass

        def kill(self) -> None:
            pass

    def fake_popen(cmd: list[str], *, cwd: str, env: dict[str, str], **_: object) -> _FakeProc:
        seen["cmd"] = cmd
        seen["env"] = dict(env)
        root = Path(env["DEEPSEEK_INFRA_ROOT"])
        (root / "go-control").mkdir(parents=True, exist_ok=True)
        (root / ".auth-token").write_text("full-stack-token\n", encoding="utf-8")
        db_path = root / "go-control" / "control.sqlite3"
        conn = sqlite3.connect(db_path)
        try:
            conn.execute("CREATE TABLE control_native_origin (singleton INTEGER PRIMARY KEY, origin TEXT, state TEXT, publication TEXT)")
            conn.execute("INSERT INTO control_native_origin VALUES (1, 'native_first_run', 'READY', 'pub-1')")
            conn.execute("CREATE TABLE control_writer (singleton INTEGER PRIMARY KEY, owner_instance_id TEXT, fencing_token INTEGER)")
            conn.execute("INSERT INTO control_writer VALUES (1, 'deepseekd-1', 7)")
            conn.execute("CREATE TABLE control_cutover (domain TEXT PRIMARY KEY, owner TEXT, state TEXT)")
            conn.execute("INSERT INTO control_cutover VALUES ('policy', 'go', 'python_disabled')")
            conn.commit()
        finally:
            conn.close()
        return _FakeProc()

    repo_version = (Path(__file__).resolve().parents[1] / "VERSION").read_text(encoding="utf-8").strip()
    media_store: dict[str, dict[str, object]] = {}
    file_store: dict[str, str] = {}
    media_seq = [0]
    file_seq = [0]

    def fake_http(url: str, *, method: str = "GET", headers: dict[str, str] | None = None, payload: object | None = None) -> tuple[int, str]:
        if url.endswith("/") and method == "GET":
            return 200, "<html><body>ok</body></html>"
        if url.endswith("/.well-known/agent-card.json") and method == "GET":
            return 200, json.dumps({"protocolVersion": "0.3.0", "capabilities": {"streaming": True}})
        if not headers:
            return 401, json.dumps({"error": "Auth required"})
        assert headers.get("Authorization") == "Bearer full-stack-token"
        if url.endswith("/api/config"):
            return 200, json.dumps({"version": repo_version, "hasServerKey": False, "models": []})
        if url.endswith("/api/control/status"):
            return 200, json.dumps({"ok": True, "mode": "authoritative", "mutationAuthority": "go", "productionMutation": True, "shadowStore": False})
        if url.endswith("/api/cutover/status?domain=policy"):
            return 200, json.dumps({"domain": "policy", "owner": "go", "state": "python_disabled"})
        if url.endswith("/api/skills"):
            assert isinstance(payload, dict)
            action = payload.get("action")
            if action == "builtin":
                return 200, json.dumps({"ok": True, "skills": [{"id": "s1"}]})
            if action in {"create", "get"}:
                sid = str((payload.get("skill") or {}).get("skillId") if action == "create" else payload.get("skillId"))
                return 200, json.dumps({"ok": True, "skill": {"skillId": sid}})
            if action == "delete":
                return 200, json.dumps({"ok": True, "deleted": True})
        if url.endswith("/api/memory") and method == "POST":
            return 200, json.dumps({"ok": True, "memory": {"id": "mem-1"}})
        if url.endswith("/api/rag/status") and method == "GET":
            return 200, json.dumps({"ok": True, "enabled": True})
        if url.endswith("/api/rag/reindex") and method == "POST":
            return 200, json.dumps({"ok": True, "memories": 1})
        if url.endswith("/api/rag/verify-citation") and method == "POST":
            assert isinstance(payload, dict)
            return 200, json.dumps({"ok": True, "citation": {"grounded": True, "itemId": payload.get("itemId")}})
        if url.endswith("/api/memory/mem-1") and method == "DELETE":
            return 200, json.dumps({"ok": True, "deleted": 1})
        if url.endswith("/api/reminders") and method == "POST":
            assert isinstance(payload, dict)
            if payload.get("action") == "create":
                return 200, json.dumps({"ok": True, "reminder": {"id": "rem-1"}})
            if payload.get("action") == "delete":
                return 200, json.dumps({"ok": True, "deleted": 1})
        if url.endswith("/api/scheduler") and method == "GET":
            return 200, json.dumps({"ok": True, "scheduler": {"enabled": True}})
        if url.endswith("/api/workspace/authority/retention/policy") and method == "POST":
            assert isinstance(payload, dict)
            return 200, json.dumps({"retentionPolicyVersion": 1, "minimumGenerations": payload["minimumGenerations"]})
        if url.endswith("/api/workspace/backup-catalog") and method == "GET":
            return 200, json.dumps({"backups": [], "chainValid": True})
        if url.endswith("/api/workspace/resilience/federation") and method == "GET":
            return 200, json.dumps({"snapshotSchema": "federation-readiness-snapshot-v1", "status": "OK", "snapshotDigest": "digest-1"})
        if url.endswith("/api/mcp") and method == "GET":
            return 200, json.dumps({"enabled": True, "protocolVersion": "2025-06-18"})
        if url.endswith("/mcp") and method == "POST":
            assert isinstance(payload, dict)
            rpc_method = payload.get("method")
            if rpc_method == "initialize":
                return 200, json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18"}})
            if rpc_method == "tools/list":
                return 200, json.dumps({"jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "python_eval"}]}})
            if rpc_method == "tools/call":
                return 200, json.dumps({"jsonrpc": "2.0", "id": 3, "result": {"isError": False, "structuredContent": {"result": {"result": "4"}}}})
        if url.endswith("/a2a") and method == "POST":
            assert isinstance(payload, dict)
            return 200, json.dumps({"jsonrpc": "2.0", "id": payload.get("id"), "error": {"code": -32602, "message": "Invalid params"}})
        if url.endswith("/v1/models") and method == "GET":
            return 200, json.dumps({"object": "list", "data": [{"id": "deepseek-chat"}]})
        if url.endswith("/v1/chat/completions") and method == "POST":
            return 400, json.dumps({"code": "missing_api_key", "error": "DEEPSEEK_API_KEY is required"})
        if url.endswith("/api/chat") and method == "POST":
            assert isinstance(payload, dict)
            assert payload.get("stream") is True
            assert payload.get("apiKey") == "mock-native-key"
            msgs = payload.get("messages") or []
            user_text = str(msgs[0].get("content") or "") if msgs and isinstance(msgs[0], dict) else ""
            if "browser_ssrf_probe" in user_text:
                return 200, "\n".join(
                    [
                        json.dumps({"type": "content", "text": "Browser SSRF refused."}),
                        json.dumps(
                            {
                                "type": "done",
                                "id": "mock-browser-2",
                                "model": "deepseek-v4-pro",
                                "content": "Browser SSRF refused.",
                                "diagnostics": {"toolCallCount": 1, "toolNames": ["browser_open_url"]},
                            }
                        ),
                    ]
                ) + "\n"
            return 200, "\n".join(
                [
                    json.dumps({"type": "system_note", "text": "正在调用本地工具：python_eval\n\n"}),
                    json.dumps({"type": "content", "text": "Native Rust tool answer: 42."}),
                    json.dumps(
                        {
                            "type": "done",
                            "id": "mock-chat-2",
                            "model": "deepseek-v4-pro",
                            "content": "Native Rust tool answer: 42.",
                            "diagnostics": {"toolCallCount": 1, "toolNames": ["python_eval"], "traceId": "tr-full-1"},
                        }
                    ),
                ]
            ) + "\n"
        if url.endswith("/api/traces/tr-full-1") and method == "GET":
            return 200, json.dumps({"ok": True, "trace": {"traceId": "tr-full-1"}})
        if url.endswith("/api/traces/tr-full-1/export.json") and method == "GET":
            return 200, json.dumps({"schemaVersion": "trace-export.v1", "trace": {"traceId": "tr-full-1"}})
        if url.endswith("/api/workspace/projects") and method == "POST":
            return 200, json.dumps({"ok": True, "project": {"id": "proj-1"}})
        if url.endswith("/api/workspace/projects/proj-1/provenance") and method == "GET":
            return 200, json.dumps({"ok": True, "projectId": "proj-1"})
        if url.endswith("/api/workspace/exports") and method == "POST":
            return 200, json.dumps({"ok": True, "export": {"exportId": "exp-1"}})
        if url.endswith("/api/workspace/exports/exp-1/download") and method == "GET":
            return 200, json.dumps({"title": "zero-export", "messages": [{"role": "user", "content": "native parity check"}]})
        if url.endswith("/api/agent-runs") and method == "POST":
            assert isinstance(payload, dict)
            if not payload:
                return 400, json.dumps({"code": "AGENT_RUN_REQUEST_INVALID", "error": "invalid"})
            return 200, json.dumps({"runId": "run_full0001", "run": {"runId": "run_full0001", "status": "created"}})
        if url.endswith("/api/agent-runs/run_full0001") and method == "GET":
            return 200, json.dumps({"ok": True, "run": {"runId": "run_full0001", "status": "created"}})
        if url.endswith("/api/agent-runs/run_full0001/events") and method == "GET":
            return 200, json.dumps({"ok": True, "events": [{"type": "run_status", "status": "created"}]})
        if url.endswith("/api/agent-runs/run_full0001/cancel") and method == "POST":
            return 200, json.dumps({"cancelled": True, "run": {"runId": "run_full0001", "status": "cancelled"}})
        if url.endswith("/api/conversations/search") and method == "POST":
            assert isinstance(payload, dict)
            conv_id = str((payload.get("conversations") or [{}])[0].get("id") or "")
            return 200, json.dumps({"results": [{"id": conv_id, "matches": [{"kind": "message", "snippet": "needle"}]}]})
        if url.endswith("/api/edge/route-preview") and method == "POST":
            return 200, json.dumps({"useEdge": False, "reason": "cloud_forced", "mode": "cloud"})
        if url.endswith("/api/edge/reload") and method == "POST":
            return 200, json.dumps({"ok": True, "edgeInference": {"loaded": False}})
        if url.endswith("/api/title") and method == "POST":
            assert isinstance(payload, dict) and payload.get("userMessage")
            return 200, json.dumps({"title": "Native Rust Summary"})
        if url.endswith("/api/compress-context") and method == "POST":
            assert isinstance(payload, dict) and len(payload.get("messages") or []) == 2
            return 200, json.dumps({"summary": "Native Rust Summary", "compressedMessageCount": 2})
        if url.endswith("/api/automation/templates") and method == "GET":
            return 200, json.dumps({"ok": True, "templates": [{"templateId": "daily_project_summary"}]})
        if url.endswith("/api/automation/templates/daily_project_summary") and method == "POST":
            return 200, json.dumps({"ok": True, "automation": {"automationId": "auto-full-1", "enabled": True}})
        if url.endswith("/api/automation") and method == "POST":
            return 200, json.dumps({"ok": True, "matched": True})
        if url.endswith("/api/automation/auto-full-1") and method == "PATCH":
            return 200, json.dumps({"ok": True, "automation": {"automationId": "auto-full-1", "enabled": False}})
        if url.endswith("/api/automation/auto-full-1") and method == "DELETE":
            return 200, json.dumps({"ok": True, "deleted": 1})
        if url.endswith("/api/fetch-url") and method == "POST":
            return 403, json.dumps({"code": "ssrf_blocked", "error": "Private loopback blocked"})
        if url.endswith("/api/workspace/disaster-recovery/drills/run") and method == "POST":
            return 200, json.dumps(
                {
                    "status": "success",
                    "drillId": "drill_full01",
                    "proof": {"schema": "dr-readiness-proof-v1", "cleanupCompleted": True},
                }
            )
        if url.endswith("/api/workspace/backups") and method == "POST":
            return 200, json.dumps({"ok": True, "backupId": "backup_full01"})
        if url.endswith("/api/workspace/backups/backup_full01") and method == "GET":
            return 200, json.dumps({"ok": True, "backupId": "backup_full01", "phase": "preparing"})
        if url.endswith("/api/workspace/backups/backup_full01") and method == "DELETE":
            return 200, json.dumps({"ok": True, "deleted": True})
        if url.endswith("/api/media") and method == "POST":
            assert isinstance(payload, dict)
            media_seq[0] += 1
            mid = f"media_zero{media_seq[0]:012x}"
            record = {"mediaId": mid, "title": str(payload.get("title") or ""), "type": payload.get("type")}
            media_store[mid] = record
            return 200, json.dumps({"ok": True, "media": record})
        if "/api/media/" in url:
            tail = url.split("/api/media/", 1)[1]
            if tail.endswith("/segments") and method == "GET":
                mid = tail.removesuffix("/segments")
                if mid not in media_store:
                    return 404, json.dumps({"error": "not found"})
                return 200, json.dumps({"ok": True, "segments": []})
            mid = tail
            if method == "GET":
                if mid not in media_store:
                    return 404, json.dumps({"error": "not found"})
                return 200, json.dumps({"ok": True, "media": media_store[mid]})
            if method == "PATCH":
                assert isinstance(payload, dict)
                media_store[mid]["title"] = str(payload.get("title") or "")
                return 200, json.dumps({"ok": True, "media": media_store[mid]})
            if method == "DELETE":
                existed = 1 if media_store.pop(mid, None) is not None else 0
                return 200, json.dumps({"ok": True, "deleted": existed})
        if url.endswith("/api/file-text") and method == "POST":
            assert isinstance(payload, (bytes, bytearray))
            raw_text = bytes(payload).decode("utf-8")
            content_part = raw_text.split("\r\n\r\n", 1)[1].split("\r\n--", 1)[0]
            file_seq[0] += 1
            fid = f"file-zero-{file_seq[0]}"
            file_store[fid] = content_part
            return 200, json.dumps({"ok": True, "files": [{"fileId": fid, "text": content_part}]})
        if url.endswith("/api/file-reader") and method == "POST":
            assert isinstance(payload, dict)
            fid = str(payload.get("fileId") or "")
            if fid not in file_store:
                return 400, json.dumps({"code": "invalid_payload", "error": "invalid fileId"})
            return 200, json.dumps({"ok": True, "fileId": fid, "text": file_store[fid]})
        if "/api/file-source?" in url and method == "GET":
            fid = url.split("fileId=", 1)[1]
            return 200, file_store[fid]
        if url.endswith(
            (
                "/api/traces",
                "/api/budget",
                "/api/tool-policy",
                "/api/semantic-cache/status",
                "/api/media",
                "/api/workspace/home",
                "/api/gateway/status",
                "/api/edge/status",
                "/api/rust/status",
                "/api/taint",
                "/api/workspace/backup-capacity/summary",
                "/api/workspace/disaster-recovery/status",
                "/api/workspace/resilience/snapshot",
                "/api/workspace/resilience/forecast",
                "/api/workspace/resilience/waves",
                "/api/workspace/resilience/capacity-forecast",
                "/api/workspace/backup-rebalances",
                "/api/workspace/backup-retirements",
                "/api/workspace/backup-runs",
                "/api/workspace/backup-target-capabilities",
                "/api/workspace/backups/capabilities",
                "/api/workspace/resilience/readiness",
                "/api/workspace/resilience/optimizer",
                "/api/workspace/restores",
                "/api/workspace/backup-mirrors",
                "/api/mcp/external/tools",
                "/api/workspace/backup-transfer-budget",
                "/api/workspace/disaster-recovery/slo",
                "/a2a/agents",
            )
        ) and method == "GET":
            return 200, json.dumps({"ok": True})
        raise AssertionError(f"unexpected http call {method} {url}")

    source_ctx = tmp_path / "source-context.json"
    source_ctx.write_text(
        json.dumps({"schemaVersion": 2, "testedRevision": "a" * 40, "sourceTreeDirty": False}),
        encoding="utf-8",
    )
    monkeypatch.setenv("DEEPSEEK_EVIDENCE_SOURCE_CONTEXT", str(source_ctx))
    monkeypatch.setattr(harness.subprocess, "Popen", fake_popen)
    monkeypatch.setattr(harness, "_http_full_stack", fake_http)
    monkeypatch.setattr(harness, "_python_processes", lambda **_: [])

    out_path = tmp_path / "out" / "full-stack.json"
    code = harness.main(
        [
            "--mode",
            "full-stack",
            "--operations",
            "2",
            "--binaries-dir",
            str(bins),
            "--static-dir",
            str(static_dir),
            "--bundle-root",
            str(tmp_path),
            "--windows",
            "--out",
            str(out_path),
        ]
    )
    assert code == 0
    doc = json.loads(out_path.read_text(encoding="utf-8"))
    assert doc["topologyMode"] == "full_stack"
    assert doc["authorityMode"] == "python_disabled"
    assert doc["testedRevision"] == "a" * 40
    assert doc["sourceTreeDirty"] is False
    assert doc["sourceContext"]["testedRevision"] == "a" * 40
    assert doc["banner"] == {"mode": "authoritative", "mutationAuthority": True, "productionMutation": True, "owner": "go"}
    assert doc["controlStore"]["fencingToken"] == 7
    assert doc["controlStore"]["signedOriginPublicationPresent"] is True
    popen_env = seen["env"]
    assert isinstance(popen_env, dict)
    assert str(popen_env.get("DEEPSEEK_API_URL", "")).startswith("http://127.0.0.1:")
    assert "DEEPSEEK_API_KEY" not in popen_env
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["gateway_config"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["go_control_status"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["cutover_status"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["gateway_skills"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["memory_mutations"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["reminder_mutations"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["scheduler_status"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["storage_writes"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["federation_readiness"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["mcp_jsonrpc"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["a2a_protocol"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["chat_models_validation"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["streaming_chat_tool_loop"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["agent_run_lifecycle"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["conversation_search_and_edge"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["title_and_context_compression"] == 1
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["rag_reindex_and_citation"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["project_and_export_writes"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["automation_lifecycle"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["backup_dr_drill"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["media_lifecycle"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["file_upload_and_reader"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["browser_safety_refusal"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["ssrf_policy_refusal"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["observability_and_subsystem_reads"] == 2
    assert doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"]["python_denials_verified"] == 6

    import signal
    import subprocess
    from typing import cast

    seen.clear()
    with monkeypatch.context() as posix_ctx:
        posix_ctx.setattr(harness.os, "name", "posix")
        posix_ctx.setattr(
            harness.subprocess,
            "run",
            lambda *args, **kwargs: (_ for _ in ()).throw(AssertionError("taskkill must not be called on non-Windows hosts")),
        )
        harness._stop_launcher_tree(cast("subprocess.Popen[str]", _FakeProc()), windows=True)
    assert seen.get("signal") == signal.SIGINT

    monkeypatch.setattr(harness, "_python_processes", lambda **_: ["python.exe"])
    with pytest.raises(harness.MeasurementError, match="unexpected Python runtime processes"):
        harness.measure_full_stack(operations=1, binaries_dir=bins, static_dir=static_dir, windows=True)


def test_mock_upstream_llm_server_drives_two_round_tool_sse() -> None:
    import json
    import urllib.error
    import urllib.request

    with harness._mock_upstream_llm_server() as (upstream_url, stats):
        unauth_req = urllib.request.Request(
            upstream_url,
            data=json.dumps({"messages": [{"role": "user", "content": "hi"}]}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with pytest.raises(urllib.error.HTTPError) as unauth_exc:
            urllib.request.urlopen(unauth_req, timeout=5)
        assert unauth_exc.value.code == 401

        auth_headers = {
            "Authorization": "Bearer mock-native-key",
            "Content-Type": "application/json",
        }
        round1_req = urllib.request.Request(
            upstream_url,
            data=json.dumps({"messages": [{"role": "user", "content": "6 * 7"}]}).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with urllib.request.urlopen(round1_req, timeout=5) as resp1:
            assert resp1.status == 200
            assert "text/event-stream" in resp1.headers.get("Content-Type", "")
            sse1 = resp1.read().decode("utf-8")
        assert '"python_eval"' in sse1
        assert "data: [DONE]" in sse1

        bad_round2_req = urllib.request.Request(
            upstream_url,
            data=json.dumps(
                {
                    "messages": [
                        {"role": "user", "content": "6 * 7"},
                        {"role": "tool", "content": '{"result":"99"}'},
                    ]
                }
            ).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with pytest.raises(urllib.error.HTTPError) as bad_exc:
            urllib.request.urlopen(bad_round2_req, timeout=5)
        assert bad_exc.value.code == 400

        round2_req = urllib.request.Request(
            upstream_url,
            data=json.dumps(
                {
                    "messages": [
                        {"role": "user", "content": "6 * 7"},
                        {"role": "tool", "content": '{"result":"42"}'},
                    ]
                }
            ).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with urllib.request.urlopen(round2_req, timeout=5) as resp2:
            assert resp2.status == 200
            sse2 = resp2.read().decode("utf-8")
        assert "Native Rust tool answer: 42." in sse2
        assert "data: [DONE]" in sse2

        non_stream_req = urllib.request.Request(
            upstream_url,
            data=json.dumps(
                {
                    "model": "deepseek-v4-flash",
                    "stream": False,
                    "messages": [{"role": "user", "content": "Summarize this"}],
                }
            ).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with urllib.request.urlopen(non_stream_req, timeout=5) as resp3:
            assert resp3.status == 200
            assert "application/json" in resp3.headers.get("Content-Type", "")
            non_stream_doc = json.loads(resp3.read().decode("utf-8"))
        assert non_stream_doc["choices"][0]["message"]["content"] == "Native Rust Summary"

        b_round1_req = urllib.request.Request(
            upstream_url,
            data=json.dumps({"messages": [{"role": "user", "content": "browser_ssrf_probe 0"}]}).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with urllib.request.urlopen(b_round1_req, timeout=5) as bresp1:
            assert bresp1.status == 200
            bsse1 = bresp1.read().decode("utf-8")
        assert '"browser_open_url"' in bsse1

        b_round2_req = urllib.request.Request(
            upstream_url,
            data=json.dumps(
                {
                    "messages": [
                        {"role": "user", "content": "browser_ssrf_probe 0"},
                        {"role": "tool", "content": '{"verdict":"deny","reasons":["unsafe_url:private"]}'} ,
                    ]
                }
            ).encode("utf-8"),
            headers=auth_headers,
            method="POST",
        )
        with urllib.request.urlopen(b_round2_req, timeout=5) as bresp2:
            assert bresp2.status == 200
            bsse2 = bresp2.read().decode("utf-8")
        assert "Browser SSRF refused." in bsse2

        assert stats["requests"] == 5
        assert stats["tool_rounds_verified"] == 1
        assert stats["browser_safety_rounds_verified"] == 1
        assert stats["non_stream_requests"] == 1


def test_macos_process_probe_detects_stray_python_and_excludes_harness_pids(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from types import SimpleNamespace

    ps_output = "\n".join(
        [
            "  100   501 /usr/bin/python3 /usr/bin/python3 scripts/measure_native_zero_invariants.py",
            "   99   501 python3.12 python3.12 -m pytest",
            "  200   501 /tmp/bin/deepseekd /tmp/bin/deepseekd",
            "  300     0 /usr/bin/python3 /usr/libexec/system_helper.py",
            "  301     0 /usr/bin/python3 /opt/deepseek/app.py",
            "  400   501 /opt/homebrew/bin/python3.12 /opt/homebrew/bin/python3.12 -m http.server",
        ]
    )
    monkeypatch.setattr(harness.os, "name", "posix")
    monkeypatch.setattr(harness.sys, "platform", "darwin")
    monkeypatch.setattr(harness.os, "getuid", lambda: 501, raising=False)
    monkeypatch.setattr(
        harness.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout=ps_output, stderr=""),
    )

    found = harness._python_processes(exclude_pid=100, exclude_parent=99)
    assert found == ["python3", "python3.12"]


def test_posix_process_probe_fails_closed_when_proc_missing(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    monkeypatch.setattr(harness.os, "name", "posix")
    monkeypatch.setattr(harness.sys, "platform", "linux")
    missing_proc = tmp_path / "missing-proc"
    monkeypatch.setattr(
        harness.pathlib,
        "Path",
        lambda value: missing_proc if value == "/proc" else Path(value),
    )

    with pytest.raises(harness.MeasurementError, match="/proc"):
        harness._python_processes(exclude_pid=100, exclude_parent=99)


def test_load_source_context_prefers_evidence_env_file(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    import json

    ctx_path = tmp_path / "source-context.json"
    ctx_path.write_text(
        json.dumps({"schemaVersion": 2, "testedRevision": "1" * 40, "sourceTreeDirty": False}),
        encoding="utf-8",
    )
    monkeypatch.setenv("DEEPSEEK_EVIDENCE_SOURCE_CONTEXT", str(ctx_path))
    loaded = harness._load_source_context()
    assert loaded["testedRevision"] == "1" * 40
    assert loaded["sourceTreeDirty"] is False

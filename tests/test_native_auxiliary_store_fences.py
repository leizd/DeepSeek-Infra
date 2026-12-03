"""Trace and generated-file writers cannot survive their native handover."""
from pathlib import Path
from contextlib import closing
import sqlite3

import pytest

from deepseek_infra.infra.native_runtime.authority import PythonWriterMechanicallyDeniedError
from deepseek_infra.infra.observability import observability
from deepseek_infra.infra.skills import evidence
from deepseek_infra.infra.tool_runtime import generated_files
from deepseek_infra.core.errors import AppError
from deepseek_infra.infra.skills import analytics, registry, runner
from deepseek_infra.infra.workspace import mutation_gate


def write_retained(path: Path) -> None:
    path.write_text("retained", encoding="utf-8")


def test_trace_handover_refuses_schema_and_all_existing_writer_paths(
    tmp_settings: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    trace = observability.start_trace(kind="skill", title="Before handover")
    span = observability.start_span(trace, name="skill.run", kind="skill_run")
    span.finish(output_data={"count": 1})
    observability.finish_trace(trace)
    assert trace
    with sqlite3.connect(observability.TRACE_DB) as conn:
        before = conn.iterdump()
        saved = list(before)
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    with pytest.raises(PythonWriterMechanicallyDeniedError, match="observability_trace_store"):
        observability.connect_db()
    with sqlite3.connect(observability.TRACE_DB) as conn:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="observability_trace_store"):
            observability.initialize_schema(conn)
    # The tracing facade deliberately records errors instead of failing business
    # requests. Its swallowed errors must still leave every table unchanged.
    observability.start_trace(kind="skill", title="Denied")
    observability.finish_trace(trace, status="error", error="Denied update")
    span.finish(output_data={"count": 2})
    with sqlite3.connect(observability.TRACE_DB) as conn:
        assert list(conn.iterdump()) == saved


def test_generated_handover_refuses_file_callback_cleanup_and_artifact_index(
    tmp_settings: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    file = generated_files.store_generated_file("Before handover", "md", write_retained)
    evidence.register_generated_artifact(file, tool="skill_markdown", skill_id="native-test", skill_run_id="before-handover")
    directory = generated_files.GENERATED_DIR
    before = {str(path.relative_to(directory)): path.read_bytes() for path in directory.rglob("*") if path.is_file()}
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    invoked = []
    for write in [
        lambda: generated_files.store_generated_file("Denied", "md", lambda path: invoked.append(path)),
        generated_files.cleanup_generated_files,
        lambda: evidence.save_artifact_index([]),
        lambda: generated_files.save_generated_file_to_downloads(file["fileId"], downloads_dir=tmp_settings / "downloads"),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="generated_files_store"):
            write()
    assert not invoked
    assert {str(path.relative_to(directory)): path.read_bytes() for path in directory.rglob("*") if path.is_file()} == before


def test_trace_recovery_fence_refuses_schema_and_swallowed_facade_writes(tmp_settings: Path) -> None:
    trace = observability.start_trace(kind="skill", title="Retained trace")
    span = observability.start_span(trace, name="retained", kind="skill_run")
    span.finish()
    observability.finish_trace(trace)
    with closing(sqlite3.connect(observability.TRACE_DB)) as connection:
        before = list(connection.iterdump())
    mutation_gate.write_fence({"restoreId": "trace-recovery"}, root=tmp_settings)
    with pytest.raises(AppError) as failure:
        observability.connect_db()
    assert failure.value.status == 423
    observability.start_trace(kind="skill", title="Fenced trace")
    observability.finish_trace(trace, status="error", error="Fenced update")
    span.finish(status="error", error="Fenced span")
    with closing(sqlite3.connect(observability.TRACE_DB)) as connection:
        assert list(connection.iterdump()) == before


def test_generated_recovery_fence_denies_callback_cleanup_index_and_download(tmp_settings: Path) -> None:
    file = generated_files.store_generated_file("Retained", "md", write_retained)
    evidence.register_generated_artifact(file, skill_id="fixture", skill_run_id="retained")
    before = {str(path.relative_to(tmp_settings)): path.read_bytes() for path in generated_files.GENERATED_DIR.rglob("*") if path.is_file()}
    mutation_gate.write_fence({"restoreId": "generated-recovery"}, root=tmp_settings)
    invoked = []
    for write in [
        lambda: generated_files.store_generated_file("Denied", "md", lambda path: invoked.append(path)),
        generated_files.cleanup_generated_files,
        lambda: evidence.save_artifact_index([]),
        lambda: generated_files.save_generated_file_to_downloads(file["fileId"], downloads_dir=tmp_settings / "downloads"),
    ]:
        with pytest.raises(AppError) as failure:
            write()
        assert failure.value.status == 423
    assert not invoked
    assert not (tmp_settings / "downloads").exists()
    assert {str(path.relative_to(tmp_settings)): path.read_bytes() for path in generated_files.GENERATED_DIR.rglob("*") if path.is_file()} == before


def test_transient_skill_run_recovery_fence_prevents_trace_side_effects(tmp_settings: Path) -> None:
    registry.create_custom_skill({"skillId": "transient-recovery", "name": "Transient", "description": "Recovery fixture", "version": "1.0",
                                  "systemPrompt": "Explain topic", "inputSchema": {"type": "object", "required": ["topic"]},
                                  "outputSchema": {"type": "object"}, "allowedTools": [], "memoryPolicy": {"scope": "none"},
                                  "artifactPolicy": {"types": [], "autoSave": False}, "projectBinding": {"enabled": False}})
    mutation_gate.write_fence({"restoreId": "run-recovery"}, root=tmp_settings)
    with pytest.raises(AppError) as failure:
        runner.run_skill("transient-recovery", {"topic": "Denied"}, offline=True, persist=False)
    assert failure.value.status == 423
    assert not observability.TRACE_DIR.exists()


def test_run_summary_redacts_credential_fields_and_keeps_input_order() -> None:
    payload = {"topic": "Retained topic", "apiKey": "private-api-key", "AUTHORIZATION": "private-header", "TavilyApiKey": "private-search-key"}
    assert analytics.summarize_payload(payload) == "topic=Retained topic, apiKey=[redacted], AUTHORIZATION=[redacted], TavilyApiKey=[redacted]"
    sanitized = observability.sanitize_value(payload, limit=1000)
    assert sanitized == {"topic": "Retained topic", "apiKey": "[redacted]", "AUTHORIZATION": "[redacted]", "TavilyApiKey": "[redacted]"}


def test_auxiliary_runtime_stores_deny_python_writes_while_preserving_reads(
    tmp_settings: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import urllib.request

    from deepseek_infra.infra.automation import actions, history, registry
    from deepseek_infra.infra.gateway import budget_manager, resiliency, scheduler, semantic_cache
    from deepseek_infra.infra.tool_runtime import tool_policy

    audit_dir = tmp_settings / ".tool-audit"
    monkeypatch.setattr(tool_policy, "TOOL_POLICY_AUDIT_ENABLED", True)
    monkeypatch.setattr(tool_policy, "TOOL_POLICY_AUDIT_DIR", audit_dir)
    monkeypatch.setattr(tool_policy, "TOOL_POLICY_AUDIT_LOG", audit_dir / "audit.jsonl")
    monkeypatch.setattr(scheduler, "GATEWAY_REQUEST_QUEUE_DB", tmp_settings / ".request-queue" / "queue.sqlite3")

    # Check read handback on an uninitialized workspace BEFORE writing anything in Python.
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    assert budget_manager.daily_spend("project:aux")["totalTokens"] == 0
    assert not budget_manager.BUDGET_DIR.exists()
    assert resiliency.request_queue_status()["counts"] == {}
    assert not resiliency.GATEWAY_REQUEST_QUEUE_DIR.exists()
    assert semantic_cache.status()["items"] == 0
    assert not semantic_cache.SEMANTIC_CACHE_DIR.exists()
    assert scheduler.dlq_status()["count"] == 0
    assert not scheduler.SCHEDULER_DIR.exists()
    assert registry.list_automations() == []
    assert tool_policy.read_recent_audit() == []

    # Under go_authoritative (control plane cutover), Rust data stores must remain Python-writable.
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "go_authoritative")
    monkeypatch.setenv("DEEPSEEK_GO_CONTROL", "1")
    budget_manager.record_spend("project:aux", prompt_tokens=100, completion_tokens=50, cost_usd=0.01, model_calls=1)
    assert budget_manager.daily_spend("project:aux")["totalTokens"] == 150

    # Under default mode, populate all 6 stores cleanly so read handback can be verified next.
    monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)
    monkeypatch.delenv("DEEPSEEK_GO_CONTROL", raising=False)

    created_auto = registry.create_automation(
        {
            "name": "Nightly audit",
            "trigger": {"type": "manual"},
            "action": {"type": "project_summary", "projectId": ""},
        }
    )
    auto_id = created_auto["automationId"]
    history.record_run(
        {
            "runId": "run-1",
            "automationId": auto_id,
            "status": "success",
            "startedAtMs": 1000,
            "finishedAtMs": 1200,
        }
    )
    actions._write_state(auto_id, {"lastHash": "abc"})

    cache_payload = {"model": "deepseek-v4-pro", "messages": [{"role": "user", "content": "Explain native store cutover"}]}
    cache_body = {"model": "deepseek-v4-pro", "messages": [{"role": "user", "content": "Explain native store cutover"}]}
    stored = semantic_cache.store(
        cache_payload,
        cache_body,
        {"model": "deepseek-v4-pro", "content": "Native stores use single-writer fences to prevent split brain cleanly."},
    )
    assert stored["stored"] is True

    class _ImmediateResp:
        def read(self) -> bytes:
            return b"ok"

    monkeypatch.setattr(resiliency.urllib.request, "urlopen", lambda req, timeout: _ImmediateResp())
    resiliency.open_with_resiliency(
        urllib.request.Request("https://api.example.test", data=b"{}"),
        timeout=1,
        kind="aux-test",
        payload={"fingerprint": "aux-1"},
    )
    scheduler.record_dead_letter(kind="deepseek_json", reason="retry_exhausted", key="aux", attempts=2)

    policy = tool_policy.ToolPolicy(capability="critic", audit=True, scope="project:aux")
    policy.evaluate("web_search", {"query": "q", "intent": "general"})
    tool_policy.write_external_audit_entry(
        server="fs",
        tool="read",
        bridged_tool="mcp__fs__read",
        args_hash="sha256:0000",
        policy_verdict="allow",
        risk="low",
        latency_ms=5,
    )

    # Now flip to python_disabled: Python reads succeed without mutation; every Python write raises.
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")

    assert len(registry.list_automations()) == 1
    assert len(history.list_runs(automation_id=auto_id)) == 1
    assert actions._load_state(auto_id) == {"lastHash": "abc"}
    for deny_auto in [
        lambda: registry.create_automation({"name": "Denied", "trigger": {"type": "manual"}, "action": {"type": "project_summary"}}),
        lambda: history.record_run({"runId": "run-2", "automationId": auto_id, "status": "success"}),
        lambda: actions._write_state(auto_id, {"lastHash": "denied"}),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="automation_store"):
            deny_auto()
    with pytest.raises(PythonWriterMechanicallyDeniedError, match="generated_files_store"):
        actions._persist_content_outputs(
            {"projectId": "p1", "output": {"createArtifact": True}},
            run_id="run-1",
            title="Denied",
            content="hello",
            item_type="note",
            save_item=False,
        )
    assert not (tmp_settings / ".generated").exists()
    assert len(registry.list_automations()) == 1
    assert len(history.list_runs(automation_id=auto_id)) == 1
    assert actions._load_state(auto_id) == {"lastHash": "abc"}

    assert semantic_cache.status()["items"] == 1
    hit = semantic_cache.lookup(cache_payload, cache_body)
    assert hit.hit is True
    for deny_cache in [
        semantic_cache.connect_db,
        lambda: semantic_cache.store(cache_payload, cache_body, {"content": "Another valid long response for test."}),
        semantic_cache.clear,
        lambda: semantic_cache.touch_cache("missing"),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="semantic_cache_store"):
            deny_cache()
    assert semantic_cache.status()["items"] == 1
    assert semantic_cache.status()["hits"] == 0

    assert resiliency.request_queue_status()["counts"]["succeeded"] == 1
    for deny_queue in [
        resiliency._connect,
        resiliency._ensure_db,
        lambda: resiliency._create_item("aux", {}, max_attempts=1),
        lambda: resiliency._update_item("id", "failed", 1, next_attempt_at=0.0, result={}, last_error="err"),
        lambda: resiliency.open_with_resiliency(
            urllib.request.Request("https://api.example.test", data=b"{}"),
            timeout=1,
            kind="aux-denied",
            payload={"fingerprint": "aux-denied"},
        ),
        scheduler.recover_orphans,
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="request_queue_store"):
            deny_queue()

    assert scheduler.dlq_status()["count"] == 1
    assert len(scheduler.dead_letters(10)) == 1
    for deny_dlq in [
        scheduler._dlq_connect,
        scheduler._ensure_dlq_db,
        lambda: scheduler.record_dead_letter(kind="deepseek_json", reason="denied"),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="scheduler_dlq_store"):
            deny_dlq()
    assert scheduler.dlq_status()["count"] == 1

    assert budget_manager.daily_spend("project:aux")["totalTokens"] == 150
    for deny_budget in [
        budget_manager.connect_db,
        lambda: budget_manager.record_spend("project:aux", prompt_tokens=999),
        lambda: budget_manager.record_request_spend({}, "deepseek-v4-pro", {"prompt_tokens": 10}),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="budget_ledger_store"):
            deny_budget()
    assert budget_manager.daily_spend("project:aux")["totalTokens"] == 150

    before_audit = tool_policy.read_recent_audit(10)
    assert len(before_audit) == 2
    for deny_audit in [
        lambda: policy.evaluate("web_search", {"query": "denied", "intent": "general"}),
        lambda: tool_policy.write_external_audit_entry(
            server="fs",
            tool="write",
            bridged_tool="mcp__fs__write",
            args_hash="sha256:1111",
            policy_verdict="deny",
            risk="medium",
            latency_ms=2,
        ),
    ]:
        with pytest.raises(PythonWriterMechanicallyDeniedError, match="tool_audit_store"):
            deny_audit()
    assert len(tool_policy.read_recent_audit(10)) == 2


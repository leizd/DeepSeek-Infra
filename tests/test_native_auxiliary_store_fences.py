"""Trace and generated-file writers cannot survive their native handover."""
from pathlib import Path
from contextlib import closing
import sqlite3

import pytest

from deepseek_infra.core import config
from deepseek_infra.core.errors import AppError
from deepseek_infra.infra.browser import (
    controller as browser_controller,
    downloads as browser_downloads,
    safety as browser_safety,
    session as browser_session,
)
from deepseek_infra.infra.native_runtime.authority import PythonWriterMechanicallyDeniedError
from deepseek_infra.infra.observability import observability
from deepseek_infra.infra.rag import files, local_rag
from deepseek_infra.infra.skills import analytics, evidence, registry, runner
from deepseek_infra.infra.tool_runtime import generated_files, search, tools
from deepseek_infra.infra.workspace import (
    autonomous_action_policy,
    mutation_gate,
    projects,
    resilience_action_journal,
    resilience_cost_model,
    resilience_forecast_backtest,
    resilience_forecast_registry,
    resilience_placement_optimizer,
    resilience_risk_observations,
    resilience_slo_ledger,
    resilience_wave_executor,
)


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


def test_cache_rag_and_browser_stores_deny_python_writes_while_preserving_reads(
    tmp_settings: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    try:
        # 1. Empty workspace under python_disabled: reads return empty/missing without creating dot-dirs; writes deny.
        monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
        assert files.FILE_CACHE_DIR.exists() is False
        assert search.SEARCH_CACHE_DIR.exists() is False
        assert local_rag.LOCAL_RAG_DIR.exists() is False
        assert config.BROWSER_AUDIT_DIR.exists() is False
        assert config.BROWSER_DOWNLOADS_DIR.exists() is False
        assert config.BROWSER_PROFILES_DIR.exists() is False

        with pytest.raises(AppError):
            files.load_cached_file("0" * 32)
        assert search.load_search_cache("missing native query") is None
        assert tools.load_fetch_url_cache("https://example.com/missing") is None
        assert local_rag.status()["indexedItems"] == 0
        assert local_rag.search("native rust", collection=local_rag.COLLECTION_FILES) == []
        assert local_rag.get_chunk("chunk-missing") is None

        assert files.FILE_CACHE_DIR.exists() is False
        assert search.SEARCH_CACHE_DIR.exists() is False
        assert local_rag.LOCAL_RAG_DIR.exists() is False

        for domain, deny_empty in [
            ("file_cache_store", files.cleanup_file_cache),
            ("search_cache_store", search.cleanup_search_cache),
            ("local_rag_store", local_rag.connect_db),
            (
                "browser_state_store",
                lambda: browser_safety.audit_decision(
                    browser_safety.BrowserSafetyDecision("read_page", browser_safety.ALLOW, "low"),
                    {"action": "read_page"},
                ),
            ),
        ]:
            with pytest.raises(PythonWriterMechanicallyDeniedError, match=domain):
                deny_empty()

        # 2. Populate all four store families in default Python-authoritative mode.
        monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)
        project = projects.create_project("Cache Scope")
        project_id = str(project["projectId"])
        global_file_id = files.cache_file_chunks(
            "global.pdf",
            "application/pdf",
            8,
            "pdf",
            "native fastcdc chunk",
            [{"index": 0, "text": "native fastcdc chunk", "start": 0, "end": 20}],
            source_bytes=b"%PDF-1.4",
            page_count=1,
        )
        project_file_id = files.cache_file_chunks(
            "project.txt",
            "text/plain",
            5,
            "text",
            "project scoped chunk",
            [{"index": 0, "text": "project scoped chunk", "start": 0, "end": 20}],
            source_bytes=b"hello",
            project_id=project_id,
        )
        search.save_search_cache("native rust", {"status": "done", "results": [{"title": "T"}]})
        tools.save_fetch_url_cache("https://example.com/native", {"title": "Native Example", "text": "ok"})
        local_rag.upsert_items(
            [
                {
                    "item_id": "chunk-native-1",
                    "collection": local_rag.COLLECTION_FILES,
                    "source_id": global_file_id,
                    "project_id": "",
                    "chunk_index": 0,
                    "name": "global.pdf",
                    "kind": "pdf",
                    "scope": "global",
                    "text": "native fastcdc chunk for rag readback",
                    "metadata": {"lineStart": 1, "lineEnd": 1, "page": 1},
                }
            ]
        )
        browser_safety.audit_decision(
            browser_safety.BrowserSafetyDecision("read_page", browser_safety.ALLOW, "low"),
            {"action": "read_page"},
        )
        session = browser_session.create_session(engine="static")
        profile_marker = Path(session.profile_dir) / "profile-state.json"
        profile_marker.parent.mkdir(parents=True, exist_ok=True)
        profile_marker.write_text('{"preserved": true}', encoding="utf-8")
        saved_download = browser_downloads.save_download_bytes(
            session.browser_session_id,
            "report.txt",
            b"downloaded",
            source_url="https://example.com/report.txt",
        )
        assert Path(saved_download["path"]).is_file()

        # 3. Switch to python_disabled: read handback stays functional (without writing PNG sidecars) and writes deny.
        monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")

        assert files.load_cached_file(global_file_id)["name"] == "global.pdf"
        assert files.load_cached_file(project_file_id, project_id=project_id)["name"] == "project.txt"
        rendered_png = b"\x89PNG\r\n\x1a\nhandback"
        monkeypatch.setattr(files, "render_pdf_page_png", lambda *_args, **_kwargs: (rendered_png, 1, 1))
        _, png_bytes, rendered_page, total_pages = files.file_page_image(global_file_id, page=1, scale=1.0)
        assert (png_bytes, rendered_page, total_pages) == (rendered_png, 1, 1)
        assert not (files.FILE_CACHE_DIR / f"{global_file_id}.page-1-100.png").exists()

        assert search.load_search_cache("native rust") == {"status": "done", "results": [{"title": "T"}]}
        assert tools.load_fetch_url_cache("https://example.com/native") == {"title": "Native Example", "text": "ok"}
        assert local_rag.status()["indexedItems"] >= 1
        assert local_rag.search("native fastcdc", collection=local_rag.COLLECTION_FILES)
        loaded_chunk = local_rag.get_chunk("chunk-native-1")
        assert loaded_chunk is not None and loaded_chunk["item_id"] == "chunk-native-1"
        verified = local_rag.verify_citation("chunk-native-1", "native fastcdc chunk")
        assert verified["grounded"] is True

        for domain, deny_write in [
            (
                "file_cache_store",
                lambda: files.cache_file_chunks(
                    "denied.txt",
                    "text/plain",
                    6,
                    "text",
                    "denied",
                    [{"index": 0, "text": "denied", "start": 0, "end": 6}],
                    source_bytes=b"denied",
                ),
            ),
            (
                "project_metadata_store",
                lambda: files.cache_file_chunks(
                    "denied-proj.txt",
                    "text/plain",
                    6,
                    "text",
                    "denied",
                    [{"index": 0, "text": "denied", "start": 0, "end": 6}],
                    source_bytes=b"denied",
                    project_id=project_id,
                ),
            ),
            ("file_cache_store", files.cleanup_file_cache),
            ("search_cache_store", lambda: search.save_search_cache("denied", {"status": "done"})),
            ("search_cache_store", search.cleanup_search_cache),
            ("search_cache_store", lambda: tools.save_fetch_url_cache("https://example.com/denied", {"title": "Denied"})),
            ("local_rag_store", local_rag.connect_db),
            ("local_rag_store", lambda: local_rag.upsert_items([{"item_id": "denied", "text": "denied"}])),
            ("local_rag_store", lambda: local_rag.delete_items(collection=local_rag.COLLECTION_FILES)),
            ("local_rag_store", local_rag.rebuild_index),
            (
                "browser_state_store",
                lambda: browser_safety.audit_decision(
                    browser_safety.BrowserSafetyDecision("read_page", browser_safety.ALLOW, "low"),
                    {"action": "denied"},
                ),
            ),
            ("browser_state_store", lambda: browser_downloads.isolated_download_dir(session.browser_session_id)),
            ("browser_state_store", lambda: browser_downloads.save_download_bytes(session.browser_session_id, "x.txt", b"x")),
            ("browser_state_store", lambda: browser_session.create_session(engine="static")),
            ("browser_state_store", lambda: browser_session.close_session(session.browser_session_id, remove_profile=True)),
            ("browser_state_store", lambda: browser_controller.PlaywrightController(session)),
        ]:
            with pytest.raises(PythonWriterMechanicallyDeniedError, match=domain):
                deny_write()

        # Session close with remove_profile=True must preserve the profile when denied.
        assert profile_marker.is_file()
    finally:
        monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)
        browser_session.reset_sessions_for_tests()
        browser_controller._controllers.clear()


def test_resilience_and_forecast_stores_mechanically_deny_python_under_python_disabled(
    tmp_settings: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    observation = {
        "targetId": "tgt-fence",
        "targetIncarnation": "inc-1",
        "capacityRevision": "rev-1",
        "observedAt": "2026-12-05T00:00:00Z",
        "freeBytes": 900,
    }
    try:
        # 1. Empty workspace under python_disabled: every writer raises before touching disk.
        monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
        for domain, deny_empty in [
            ("resilience_policy_store", lambda: autonomous_action_policy.set_autonomous_action_policy({"enabled": True})),
            ("resilience_policy_store", lambda: autonomous_action_policy.set_action_rate_limits({"maxConcurrentActions": 2})),
            ("resilience_slo_store", lambda: resilience_slo_ledger.record_sample("risk_detection_latency_ms", 12.5, sample_key="slo-empty")),
            (
                "resilience_slo_store",
                lambda: resilience_slo_ledger.record_burn_observation(
                    "dr_stale_minutes",
                    bad_units=0.0,
                    total_units=10.0,
                    observation_key="burn-empty",
                ),
            ),
            (
                "resilience_risk_store",
                lambda: resilience_risk_observations.observe_risk_snapshot(
                    {
                        "riskDigest": "dig-empty",
                        "generatedAt": "2026-12-05T00:00:00Z",
                        "risks": [{"type": "DR_STALENESS", "severity": "warning", "policyId": "pol-1"}],
                    }
                ),
            ),
            (
                "resilience_journal_store",
                lambda: resilience_action_journal.record_action_intent(
                    {"actionId": "act_fence_empty", "type": "CREATE_REPAIR_JOB", "parameters": {"targetId": "tgt-fence"}}
                ),
            ),
            (
                "resilience_journal_store",
                lambda: resilience_action_journal.materialize_resilience_plan(
                    {"planId": "plan_fence_empty", "inputRiskDigest": "rd-1", "actions": []}
                ),
            ),
            ("resilience_journal_store", lambda: resilience_action_journal.renew_action_lease("act_fence_empty", 1, "tok")),
            (
                "resilience_wave_store",
                lambda: resilience_wave_executor.persist_planned_schedule(
                    {"scheduleId": "sched-empty", "riskDigest": "rd-1", "executionWaves": [{"waveIndex": 0, "actions": []}]}
                ),
            ),
            ("resilience_wave_store", lambda: resilience_wave_executor.admit_wave("sched-empty", 0)),
            ("resilience_wave_store", lambda: resilience_wave_executor.run_next_wave("sched-empty")),
            (
                "resilience_cost_store",
                lambda: resilience_cost_model.put_price_catalog(
                    {"priceCatalogVersion": 1, "targets": {"tgt-fence": {"storagePerGibMonthUsd": 0.02}}}
                ),
            ),
            (
                "resilience_optimizer_store",
                lambda: resilience_placement_optimizer.record_realized_optimization(
                    "plan-dig-empty",
                    predicted_savings=10.0,
                    realized_savings=9.5,
                ),
            ),
            (
                "resilience_capacity_store",
                lambda: resilience_forecast_backtest.record_forecast_backtest(
                    "tgt-fence",
                    predicted_p50_free=1000,
                    predicted_p90_free=800,
                    actual_free=900,
                    horizon_days=30,
                    target_incarnation="inc-1",
                    capacity_revision="rev-1",
                ),
            ),
            ("resilience_capacity_store", lambda: resilience_forecast_registry.ensure_active_forecasts(observation)),
            ("resilience_capacity_store", lambda: resilience_forecast_registry.evaluate_due_forecasts(observation)),
        ]:
            with pytest.raises(PythonWriterMechanicallyDeniedError, match=domain):
                deny_empty()

        for dot_dir in (
            ".resilience-policy",
            ".resilience-slo",
            ".resilience-risk",
            ".resilience-journal",
            ".resilience-waves",
            ".resilience-cost",
            ".resilience-optimizer",
            ".resilience-capacity",
        ):
            assert not (tmp_settings / dot_dir).exists(), f"{dot_dir} should not be created when denied"

        # 2. Populate in default Python-authoritative mode.
        monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)
        autonomous_action_policy.set_autonomous_action_policy({"enabled": True})
        resilience_slo_ledger.record_sample("risk_detection_latency_ms", 10.0, sample_key="slo-fence-1")
        resilience_risk_observations.observe_risk_snapshot(
            {
                "riskDigest": "dig-1",
                "generatedAt": "2026-12-05T00:00:00Z",
                "risks": [{"type": "DR_STALENESS", "severity": "warning", "policyId": "pol-1"}],
            }
        )
        resilience_action_journal.record_action_intent(
            {"actionId": "act_fence_1", "type": "CREATE_REPAIR_JOB", "parameters": {"targetId": "tgt-fence"}}
        )
        resilience_wave_executor.persist_planned_schedule(
            {"scheduleId": "sched-fence-1", "riskDigest": "rd-1", "executionWaves": [{"waveIndex": 0, "actions": []}]}
        )
        resilience_cost_model.put_price_catalog(
            {"priceCatalogVersion": 1, "targets": {"tgt-fence": {"storagePerGibMonthUsd": 0.02}}}
        )
        resilience_placement_optimizer.record_realized_optimization(
            "plan-dig-1",
            predicted_savings=10.0,
            realized_savings=9.5,
        )
        resilience_forecast_backtest.record_forecast_backtest(
            "tgt-fence",
            predicted_p50_free=1000,
            predicted_p90_free=800,
            actual_free=900,
            horizon_days=30,
            target_incarnation="inc-1",
            capacity_revision="rev-1",
        )

        # 3. Switch back to python_disabled: reads keep working and all writes deny.
        monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
        assert autonomous_action_policy.get_autonomous_action_policy()["enabled"] is True
        slo_samples = resilience_slo_ledger.list_samples("risk_detection_latency_ms")
        assert any(sample["sampleKey"] == "slo-fence-1" for sample in slo_samples)
        assert len(resilience_risk_observations.list_open_observations()) == 1
        assert resilience_action_journal.get_action("act_fence_1") is not None
        assert resilience_wave_executor.get_schedule("sched-fence-1") is not None
        assert (resilience_cost_model.get_price_catalog() or {}).get("priceCatalogVersion") == 1
        assert (resilience_placement_optimizer.get_realized_optimization("plan-dig-1") or {}).get("planDigest") == "plan-dig-1"
        assert len(resilience_forecast_backtest.list_forecast_backtests("tgt-fence")) == 1

        for domain, deny_write in [
            ("resilience_policy_store", lambda: autonomous_action_policy.set_autonomous_action_policy({"enabled": False})),
            ("resilience_slo_store", lambda: resilience_slo_ledger.record_sample("risk_detection_latency_ms", 20.0, sample_key="slo-fence-2")),
            (
                "resilience_risk_store",
                lambda: resilience_risk_observations.observe_risk_snapshot(
                    {
                        "riskDigest": "dig-2",
                        "generatedAt": "2026-12-05T00:01:00Z",
                        "risks": [{"type": "DR_STALENESS", "severity": "critical", "policyId": "pol-2"}],
                    }
                ),
            ),
            ("resilience_journal_store", lambda: resilience_action_journal.update_action_state("act_fence_1", "CLAIMED")),
            ("resilience_journal_store", lambda: resilience_action_journal.admit_and_claim_action("act_fence_1")),
            (
                "resilience_wave_store",
                lambda: resilience_wave_executor.renew_runner_leases(
                    "sched-fence-1",
                    0,
                    instance_id="inst-1",
                    schedule_execution_epoch=1,
                    wave_execution_epoch=1,
                    runner_token="tok",
                ),
            ),
            ("resilience_wave_store", lambda: resilience_wave_executor.preempt_wave_action("sched-fence-1", "act_fence_1")),
            (
                "resilience_cost_store",
                lambda: resilience_cost_model.put_price_catalog(
                    {"priceCatalogVersion": 2, "targets": {"tgt-fence": {"storagePerGibMonthUsd": 0.03}}}
                ),
            ),
            (
                "resilience_optimizer_store",
                lambda: resilience_placement_optimizer.record_realized_optimization(
                    "plan-dig-2",
                    predicted_savings=5.0,
                    realized_savings=4.0,
                ),
            ),
            (
                "resilience_capacity_store",
                lambda: resilience_forecast_backtest.record_forecast_backtest(
                    "tgt-fence",
                    predicted_p50_free=1100,
                    predicted_p90_free=900,
                    actual_free=950,
                    horizon_days=30,
                    target_incarnation="inc-1",
                    capacity_revision="rev-1",
                ),
            ),
            ("resilience_capacity_store", lambda: resilience_forecast_registry.ensure_active_forecasts(observation)),
            ("resilience_capacity_store", lambda: resilience_forecast_registry.evaluate_due_forecasts(observation)),
        ]:
            with pytest.raises(PythonWriterMechanicallyDeniedError, match=domain):
                deny_write()
    finally:
        monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)



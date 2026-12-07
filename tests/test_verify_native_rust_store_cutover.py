"""Tests for `scripts/verify_native_rust_store_cutover.py`."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

import pytest

from deepseek_infra.infra.automation import registry as automation_registry
from deepseek_infra.infra.data import memory, projects, reminders
from deepseek_infra.infra.gateway import budget_manager, resiliency, scheduler, semantic_cache
from deepseek_infra.infra.media import library as media_library
from deepseek_infra.infra.native_runtime import authority
from deepseek_infra.infra.observability import observability
from deepseek_infra.infra.rag import files as rag_files, local_rag
from deepseek_infra.infra.skills import registry as skills_registry
from deepseek_infra.infra.tool_runtime import search as tool_search, tool_policy
from deepseek_infra.infra.workspace import (
    authority_retention,
    autonomous_action_policy,
    backup_component_cache,
    backup_dr_ledger,
    backup_drain,
    backup_incremental,
    backup_replication,
    backup_retention,
    backup_retirement,
    backup_run_plan,
    backup_spool,
    backup_write_continuity,
    backups,
    resilience_action_journal,
    resilience_capacity_history,
    resilience_cost_model,
    resilience_forecast_registry,
    resilience_placement_optimizer,
    resilience_risk_observations,
    resilience_scheduler_service,
    resilience_slo_ledger,
    resilience_wave_executor,
)
from scripts import native_workspace_store_cutover as cutover
from scripts import verify_native_rust_store_cutover as verifier


def test_seed_legacy_stores_writes_real_stores_denies_under_python_disabled_and_restores_globals(
    tmp_path: Path,
) -> None:
    before = {
        "auth_ret": authority_retention.AUTHORITY_RETENTION_DIR,
        "dr_dir": backup_dr_ledger.BACKUP_DR_DIR,
        "dr_db": backup_dr_ledger.EVIDENCE_DB,
        "retire_dir": backup_retirement.RETIREMENT_DIR,
        "retire_db": backup_retirement.RETIREMENT_DB,
        "cont_dir": backup_write_continuity.CONTINUITY_DIR,
        "drain_dir": backup_drain.DRAIN_DIR,
        "drain_db": backup_drain.DRAIN_DB,
        "restore_dir": backups.RESTORE_DIR,
        "rebalance_dir": backup_replication.REBALANCE_DIR,
        "replication_dir": backup_replication.REPLICATION_DIR,
        "retention_dir": backup_retention.BACKUP_RETENTION_DIR,
        "run_plan_dir": backup_run_plan.RUN_PLAN_DIR,
        "spool_dir": backup_spool.SPOOL_DIR,
        "index_dir": backup_incremental.INDEX_DIR,
        "index_db": backup_incremental.INDEX_DB,
        "comp_cache_dir": backup_component_cache.CACHE_DIR,
        "res_sched_dir": resilience_scheduler_service.SCHEDULER_SERVICE_DIR,
        "res_sched_db": resilience_scheduler_service.SCHEDULER_SERVICE_DB,
        "res_cap_dir": resilience_capacity_history.CAPACITY_HISTORY_DIR,
        "res_cap_db": resilience_capacity_history.CAPACITY_HISTORY_DB,
        "res_forecast_dir": resilience_forecast_registry.CAPACITY_HISTORY_DIR,
        "res_forecast_db": resilience_forecast_registry.CAPACITY_HISTORY_DB,
        "res_wave_dir": resilience_wave_executor.WAVE_EXECUTOR_DIR,
        "res_wave_db": resilience_wave_executor.WAVE_EXECUTOR_DB,
        "trace_dir": observability.TRACE_DIR,
        "trace_db": observability.TRACE_DB,
        "budget_dir": budget_manager.BUDGET_DIR,
        "budget_db": budget_manager.BUDGET_DB,
        "tool_audit_dir": tool_policy.TOOL_POLICY_AUDIT_DIR,
        "tool_audit_log": tool_policy.TOOL_POLICY_AUDIT_LOG,
        "file_cache_dir": rag_files.FILE_CACHE_DIR,
        "media_dir": media_library.MEDIA_DIR,
        "sched_dir": scheduler.SCHEDULER_DIR,
        "sched_db": scheduler.SCHEDULER_DB,
        "req_q_dir": resiliency.GATEWAY_REQUEST_QUEUE_DIR,
        "req_q_db": resiliency.GATEWAY_REQUEST_QUEUE_DB,
        "cost_dir": resilience_cost_model.COST_MODEL_DIR,
        "cost_db": resilience_cost_model.COST_MODEL_DB,
        "opt_dir": resilience_placement_optimizer.OPTIMIZER_DIR,
        "opt_db": resilience_placement_optimizer.OPTIMIZER_DB,
        "search_cache_dir": tool_search.SEARCH_CACHE_DIR,
        "policy_file": autonomous_action_policy.POLICY_FILE,
        "mem_dir": memory.MEMORY_DIR,
        "mem_file": memory.MEMORY_FILE,
        "rem_dir": reminders.REMINDERS_DIR,
        "rem_file": reminders.REMINDERS_FILE,
        "proj_dir": projects.PROJECTS_DIR,
        "auto_dir": automation_registry.AUTOMATION_DIR,
        "skills_dir": skills_registry.SKILLS_DIR,
        "sc_dir": semantic_cache.SEMANTIC_CACHE_DIR,
        "sc_db": semantic_cache.SEMANTIC_CACHE_DB,
        "rag_dir": local_rag.LOCAL_RAG_DIR,
        "rag_db": local_rag.LOCAL_RAG_DB,
        "risk_dir": resilience_risk_observations.RISK_LEDGER_DIR,
        "risk_db": resilience_risk_observations.RISK_LEDGER_DB,
        "slo_dir": resilience_slo_ledger.SLO_LEDGER_DIR,
        "slo_db": resilience_slo_ledger.SLO_LEDGER_DB,
        "journal_dir": resilience_action_journal.JOURNAL_DIR,
        "journal_db": resilience_action_journal.JOURNAL_DB,
        "policy_dir": autonomous_action_policy.POLICY_DIR,
        "mode": os.environ.get("DEEPSEEK_RUNTIME_MODE"),
    }

    legacy_root = tmp_path / "legacy-seed"
    seeded = verifier.seed_legacy_stores(legacy_root)

    assert set(verifier.SUPPORTED_DOMAINS) == set(authority.RUST_DATA_DOMAINS)
    assert seeded["mechanicalDenialsVerified"] == 40
    assert (legacy_root / ".backup-authority-retention" / "policy.json").is_file()
    assert (legacy_root / ".backups" / "catalog" / "catalog-v1.jsonl").is_file()
    assert (legacy_root / ".backup-dr" / "evidence.sqlite3").is_file()
    assert (legacy_root / ".backup-drains" / "drains.sqlite3").is_file()
    assert (legacy_root / ".backup-rebalance" / "rebalance_legacy01.json").is_file()
    assert (legacy_root / ".backup-retention" / "ret-legacy-1.json").is_file()
    assert (legacy_root / ".backup-retirements" / "retirements.sqlite3").is_file()
    assert (legacy_root / ".backup-continuity" / "pol-cont-1.json").is_file()
    assert (legacy_root / ".restore-staging" / "restore_legacy01" / "drill-result.json").is_file()
    assert (legacy_root / ".backup-run-plans" / "pol-run-1" / f"{seeded['legacySlotDigest']}.json").is_file()
    assert (legacy_root / ".backup-spool" / "pol-run-1" / str(seeded["legacySlotDigest"]) / "multipart.json").is_file()
    assert (legacy_root / ".backup-index" / "index.sqlite3").is_file()
    assert (
        legacy_root
        / ".backup-component-cache"
        / "sha256"
        / str(seeded["componentCacheDigest"])[:2]
        / f"{seeded['componentCacheDigest']}.age"
    ).is_file()
    assert (legacy_root / ".resilience-scheduler" / "service.sqlite3").is_file()
    assert (legacy_root / ".resilience-capacity" / "capacity.sqlite3").is_file()
    assert (legacy_root / ".resilience-waves" / "waves.sqlite3").is_file()
    assert (legacy_root / ".traces" / "traces.sqlite3").is_file()
    assert (legacy_root / ".budget" / "budget.db").is_file()
    assert (legacy_root / ".tool-audit" / "audit.jsonl").is_file()
    assert (legacy_root / ".file-cache" / "0123456789abcdef0123456789abcdef.json").is_file()
    assert (legacy_root / ".media" / "library.json").is_file()
    assert (legacy_root / ".media" / "segments" / "media-legacy-1.json").is_file()
    assert (legacy_root / ".scheduler" / "scheduler.sqlite3").is_file()
    assert (legacy_root / ".request-queue" / "queue.sqlite3").is_file()
    assert (legacy_root / ".backup-mirror" / "legacy-sentinel.json").is_file()
    assert (legacy_root / ".resilience-policy" / "autonomous_policy.json").is_file()
    assert (legacy_root / ".resilience-cost" / "cost.sqlite3").is_file()
    assert (legacy_root / ".resilience-optimizer" / "optimizer.sqlite3").is_file()
    assert any((legacy_root / ".search-cache").iterdir())
    assert (legacy_root / ".browser-audit" / "audit.jsonl").is_file()
    assert (legacy_root / ".memory" / "memories.json").is_file()
    assert (legacy_root / ".reminders" / "reminders.json").is_file()
    assert (legacy_root / ".projects" / str(seeded["projectId"]) / "project.json").is_file()
    assert (legacy_root / ".automation" / "automations.json").is_file()
    assert (legacy_root / ".skills" / "custom" / "skill-legacy-1.json").is_file()
    assert (legacy_root / ".semantic-cache" / "cache.sqlite3").is_file()
    assert (legacy_root / ".local-rag" / "rag.sqlite3").is_file()
    assert (legacy_root / ".resilience-risk" / "risk.sqlite3").is_file()
    assert (legacy_root / ".resilience-slo" / "slo.sqlite3").is_file()
    assert (legacy_root / ".resilience-journal" / "journal.sqlite3").is_file()
    assert (legacy_root / ".generated" / "workspace-exports" / "exports.json").is_file()

    assert authority_retention.AUTHORITY_RETENTION_DIR == before["auth_ret"]
    assert backup_dr_ledger.BACKUP_DR_DIR == before["dr_dir"]
    assert backup_dr_ledger.EVIDENCE_DB == before["dr_db"]
    assert backup_retirement.RETIREMENT_DIR == before["retire_dir"]
    assert backup_retirement.RETIREMENT_DB == before["retire_db"]
    assert backup_write_continuity.CONTINUITY_DIR == before["cont_dir"]
    assert backup_drain.DRAIN_DIR == before["drain_dir"]
    assert backup_drain.DRAIN_DB == before["drain_db"]
    assert backups.RESTORE_DIR == before["restore_dir"]
    assert backup_replication.REBALANCE_DIR == before["rebalance_dir"]
    assert backup_replication.REPLICATION_DIR == before["replication_dir"]
    assert backup_retention.BACKUP_RETENTION_DIR == before["retention_dir"]
    assert backup_run_plan.RUN_PLAN_DIR == before["run_plan_dir"]
    assert backup_spool.SPOOL_DIR == before["spool_dir"]
    assert backup_incremental.INDEX_DIR == before["index_dir"]
    assert backup_incremental.INDEX_DB == before["index_db"]
    assert backup_component_cache.CACHE_DIR == before["comp_cache_dir"]
    assert resilience_scheduler_service.SCHEDULER_SERVICE_DIR == before["res_sched_dir"]
    assert resilience_scheduler_service.SCHEDULER_SERVICE_DB == before["res_sched_db"]
    assert resilience_capacity_history.CAPACITY_HISTORY_DIR == before["res_cap_dir"]
    assert resilience_capacity_history.CAPACITY_HISTORY_DB == before["res_cap_db"]
    assert resilience_forecast_registry.CAPACITY_HISTORY_DIR == before["res_forecast_dir"]
    assert resilience_forecast_registry.CAPACITY_HISTORY_DB == before["res_forecast_db"]
    assert resilience_wave_executor.WAVE_EXECUTOR_DIR == before["res_wave_dir"]
    assert resilience_wave_executor.WAVE_EXECUTOR_DB == before["res_wave_db"]
    assert observability.TRACE_DIR == before["trace_dir"]
    assert observability.TRACE_DB == before["trace_db"]
    assert budget_manager.BUDGET_DIR == before["budget_dir"]
    assert budget_manager.BUDGET_DB == before["budget_db"]
    assert tool_policy.TOOL_POLICY_AUDIT_DIR == before["tool_audit_dir"]
    assert tool_policy.TOOL_POLICY_AUDIT_LOG == before["tool_audit_log"]
    assert rag_files.FILE_CACHE_DIR == before["file_cache_dir"]
    assert media_library.MEDIA_DIR == before["media_dir"]
    assert scheduler.SCHEDULER_DIR == before["sched_dir"]
    assert scheduler.SCHEDULER_DB == before["sched_db"]
    assert resiliency.GATEWAY_REQUEST_QUEUE_DIR == before["req_q_dir"]
    assert resiliency.GATEWAY_REQUEST_QUEUE_DB == before["req_q_db"]
    assert resilience_cost_model.COST_MODEL_DIR == before["cost_dir"]
    assert resilience_cost_model.COST_MODEL_DB == before["cost_db"]
    assert resilience_placement_optimizer.OPTIMIZER_DIR == before["opt_dir"]
    assert resilience_placement_optimizer.OPTIMIZER_DB == before["opt_db"]
    assert tool_search.SEARCH_CACHE_DIR == before["search_cache_dir"]
    assert autonomous_action_policy.POLICY_FILE == before["policy_file"]
    assert memory.MEMORY_DIR == before["mem_dir"]
    assert memory.MEMORY_FILE == before["mem_file"]
    assert reminders.REMINDERS_DIR == before["rem_dir"]
    assert reminders.REMINDERS_FILE == before["rem_file"]
    assert projects.PROJECTS_DIR == before["proj_dir"]
    assert automation_registry.AUTOMATION_DIR == before["auto_dir"]
    assert skills_registry.SKILLS_DIR == before["skills_dir"]
    assert semantic_cache.SEMANTIC_CACHE_DIR == before["sc_dir"]
    assert semantic_cache.SEMANTIC_CACHE_DB == before["sc_db"]
    assert local_rag.LOCAL_RAG_DIR == before["rag_dir"]
    assert local_rag.LOCAL_RAG_DB == before["rag_db"]
    assert resilience_risk_observations.RISK_LEDGER_DIR == before["risk_dir"]
    assert resilience_risk_observations.RISK_LEDGER_DB == before["risk_db"]
    assert resilience_slo_ledger.SLO_LEDGER_DIR == before["slo_dir"]
    assert resilience_slo_ledger.SLO_LEDGER_DB == before["slo_db"]
    assert resilience_action_journal.JOURNAL_DIR == before["journal_dir"]
    assert resilience_action_journal.JOURNAL_DB == before["journal_db"]
    assert autonomous_action_policy.POLICY_DIR == before["policy_dir"]
    assert os.environ.get("DEEPSEEK_RUNTIME_MODE") == before["mode"]


def test_seed_legacy_stores_falls_back_when_optional_project_deps_missing(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    real_import = verifier.importlib.import_module

    def fake_import(name: str, package: str | None = None) -> Any:
        if name in {
            "deepseek_infra.infra.data.projects",
            "deepseek_infra.infra.skills.registry",
            "deepseek_infra.infra.gateway.semantic_cache",
            "deepseek_infra.infra.workspace.backup_retirement",
            "deepseek_infra.infra.workspace.backup_write_continuity",
            "deepseek_infra.infra.workspace.backup_drain",
            "deepseek_infra.infra.workspace.backups",
            "deepseek_infra.infra.workspace.backup_replication",
            "deepseek_infra.infra.workspace.backup_retention",
            "deepseek_infra.infra.workspace.backup_run_plan",
            "deepseek_infra.infra.workspace.backup_spool",
            "deepseek_infra.infra.workspace.backup_incremental",
            "deepseek_infra.infra.workspace.backup_component_cache",
            "deepseek_infra.infra.workspace.resilience_scheduler_service",
            "deepseek_infra.infra.workspace.resilience_capacity_history",
            "deepseek_infra.infra.workspace.resilience_forecast_registry",
            "deepseek_infra.infra.workspace.resilience_wave_executor",
            "deepseek_infra.infra.observability.observability",
            "deepseek_infra.infra.gateway.budget_manager",
            "deepseek_infra.infra.tool_runtime.tool_policy",
            "deepseek_infra.infra.rag.files",
            "deepseek_infra.infra.media.library",
            "deepseek_infra.infra.gateway.scheduler",
            "deepseek_infra.infra.gateway.resiliency",
            "deepseek_infra.infra.workspace.resilience_cost_model",
            "deepseek_infra.infra.workspace.resilience_placement_optimizer",
            "deepseek_infra.infra.tool_runtime.search",
        }:
            raise ModuleNotFoundError("No module named 'defusedxml'")
        return real_import(name, package)

    monkeypatch.setattr(verifier.importlib, "import_module", fake_import)
    legacy_root = tmp_path / "legacy-bare"
    seeded = verifier.seed_legacy_stores(legacy_root)
    assert seeded["mechanicalDenialsVerified"] == 40
    assert (legacy_root / ".projects" / str(seeded["projectId"]) / "project.json").is_file()
    assert (legacy_root / ".automation" / "automations.json").is_file()
    assert (legacy_root / ".skills" / "custom" / "skill-legacy-1.json").is_file()
    assert (legacy_root / ".semantic-cache" / "cache.sqlite3").is_file()
    assert (legacy_root / ".backup-retirements" / "retirements.sqlite3").is_file()
    assert (legacy_root / ".backup-continuity" / "pol-cont-1.json").is_file()
    assert (legacy_root / ".backup-drains" / "drains.sqlite3").is_file()
    assert (legacy_root / ".backup-rebalance" / "rebalance_legacy01.json").is_file()
    assert (legacy_root / ".backup-retention" / "ret-legacy-1.json").is_file()
    assert (legacy_root / ".restore-staging" / "restore_legacy01" / "drill-result.json").is_file()
    assert (legacy_root / ".backup-run-plans" / "pol-run-1" / f"{seeded['legacySlotDigest']}.json").is_file()
    assert (legacy_root / ".backup-spool" / "pol-run-1" / str(seeded["legacySlotDigest"]) / "multipart.json").is_file()
    assert (legacy_root / ".backup-index" / "index.sqlite3").is_file()
    assert (
        legacy_root
        / ".backup-component-cache"
        / "sha256"
        / str(seeded["componentCacheDigest"])[:2]
        / f"{seeded['componentCacheDigest']}.age"
    ).is_file()
    assert (legacy_root / ".resilience-scheduler" / "service.sqlite3").is_file()
    assert (legacy_root / ".resilience-capacity" / "capacity.sqlite3").is_file()
    assert (legacy_root / ".resilience-waves" / "waves.sqlite3").is_file()
    assert (legacy_root / ".traces" / "traces.sqlite3").is_file()
    assert (legacy_root / ".budget" / "budget.db").is_file()
    assert (legacy_root / ".tool-audit" / "audit.jsonl").is_file()
    assert (legacy_root / ".file-cache" / "0123456789abcdef0123456789abcdef.json").is_file()
    assert (legacy_root / ".media" / "library.json").is_file()
    assert (legacy_root / ".media" / "segments" / "media-legacy-1.json").is_file()
    assert (legacy_root / ".scheduler" / "scheduler.sqlite3").is_file()
    assert (legacy_root / ".request-queue" / "queue.sqlite3").is_file()
    assert (legacy_root / ".backup-mirror" / "legacy-sentinel.json").is_file()
    assert (legacy_root / ".resilience-policy" / "autonomous_policy.json").is_file()
    assert (legacy_root / ".resilience-cost" / "cost.sqlite3").is_file()
    assert (legacy_root / ".resilience-optimizer" / "optimizer.sqlite3").is_file()
    assert (legacy_root / ".search-cache" / "legacy-search.json").is_file()
    assert (legacy_root / ".browser-audit" / "audit.jsonl").is_file()


def test_transfer_s0_stores_round_trip_duplicate_refusal_and_rollback(tmp_path: Path) -> None:
    legacy_root = tmp_path / "legacy"
    runtime_root = tmp_path / "runtime"
    staging_dir = tmp_path / "staging"

    verifier.seed_legacy_stores(legacy_root)
    transferred = verifier.transfer_s0_stores(legacy_root, runtime_root, staging_dir)

    s0_store_ids = [store_id for store_id, _ in verifier.S0_STORE_DIRS]
    assert len(s0_store_ids) == 15
    for store_id in s0_store_ids:
        record = transferred["s0Stores"][store_id]
        assert record["entries"] > 0
        assert record["duplicateImportRefused"] is True
        assert record["preImportSnapshotEntries"] == 0
        assert cutover.verify_export(record["manifestPath"], record["destinationDir"])["entryDigest"] == record["entryDigest"]

        restored = cutover.rollback_store(record["snapshotDir"], record["destinationDir"], fence=True)
        assert restored["entries"] == 0
        assert cutover._inventory(record["destinationDir"]) == []


def test_main_orchestrates_all_six_phases_and_writes_report(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bins = tmp_path / "bin"
    static_dir = tmp_path / "static"
    bins.mkdir(parents=True)
    (static_dir / "ui").mkdir(parents=True)
    (static_dir / "ui" / "index.html").write_text("<html><body>native</body></html>", encoding="utf-8")
    (bins / "deepseek-gateway.exe").write_bytes(b"gw")

    monkeypatch.setattr(
        verifier,
        "_load_source_context",
        lambda version: {"testedRevision": "abc123", "sourceTreeDirty": False, "version": version},
    )

    state: dict[str, Any] = {
        "modes": [],
        "stopped": 0,
        "retention": {
            "retentionPolicyVersion": 1,
            "minimumGenerations": 6,
            "minimumAgeDays": 14,
            "checkpointInterval": 5,
            "keepMutationClasses": verifier.KEEP_MUTATION_CLASSES,
        },
        "pins": {"bk-legacy-1": True, "bk-legacy-2": False},
        "rolled_back": False,
        "memories": [{"id": "mem-legacy-1", "memoryId": "mem-legacy-1", "content": "Legacy"}],
        "reminders": None,
        "projects": None,
        "automation_enabled": True,
        "automation_deleted": False,
        "dr_audit_id": None,
        "skills": [{"skillId": "skill-legacy-1", "name": "Legacy Seeded Skill"}],
        "semantic_cache_items": 1,
        "semantic_cache_hits": 3,
        "rag_grounded": {"memory:mem-legacy-1"},
        "resilience_score": 50,
        "planned_actions": [{"actionId": "act-legacy-1", "state": "PENDING"}],
        "retirements": None,
        "continuity": {"policyId": "pol-cont-1", "policyRevision": 2, "failoverEpoch": 1},
        "drains": None,
        "restores": [{"restoreId": "restore_legacy01", "phase": "inspected"}],
        "rebalances": [{"jobId": "rebalance_legacy01", "policyId": "pol-rep-1", "phase": "complete", "destTargetId": "tg-rep-dst", "bytesTransferred": 64}],
        "backup_runs": [],
        "runtime_root": None,
        "traces": {"trace-legacy-1": {"traceId": "trace-legacy-1"}},
        "budget_prompt_tokens": 100,
        "budget_model_calls": 1,
        "files": {"0123456789abcdef0123456789abcdef": "Legacy cached document content"},
    }

    class _FakeGateway:
        def __init__(self, **kwargs: Any) -> None:
            self.runtime_mode = kwargs["runtime_mode"]
            self.runtime_root = kwargs["runtime_root"]
            self.base_url = "http://127.0.0.1:49999"

        def __enter__(self) -> _FakeGateway:
            state["modes"].append(self.runtime_mode)
            state["runtime_root"] = self.runtime_root
            if state["reminders"] is None:
                rem_items = json.loads((self.runtime_root / ".reminders" / "reminders.json").read_text(encoding="utf-8"))
                state["reminders"] = [{"id": str(item["id"]), "title": item["title"]} for item in rem_items]
            if state["projects"] is None:
                proj_files = list((self.runtime_root / ".projects").glob("*/project.json"))
                proj_data = json.loads(proj_files[0].read_text(encoding="utf-8"))
                state["projects"] = [{"id": str(proj_data["id"]), "name": str(proj_data["name"])}]
            if state["retirements"] is None:
                import sqlite3

                conn = sqlite3.connect(str(self.runtime_root / ".backup-retirements" / "retirements.sqlite3"))
                try:
                    row = conn.execute("SELECT job_id, policy_id, phase FROM copy_retirement_jobs").fetchone()
                finally:
                    conn.close()
                assert row is not None
                state["retirements"] = [{"jobId": row[0], "policyId": row[1], "phase": row[2], "reason": "legacy-retirement"}]
            if state["drains"] is None:
                import sqlite3

                conn = sqlite3.connect(str(self.runtime_root / ".backup-drains" / "drains.sqlite3"))
                try:
                    row = conn.execute("SELECT drain_id, target_id, phase FROM target_drain_jobs").fetchone()
                finally:
                    conn.close()
                assert row is not None
                state["drains"] = {row[1]: {"drainId": row[0], "targetId": row[1], "phase": row[2], "reason": "legacy-drain"}}
            if not (self.runtime_root / ".backups" / "catalog" / "catalog-v1.jsonl").exists():
                state["rolled_back"] = True
            return self

        def __exit__(self, *_args: object) -> None:
            state["stopped"] += 1

    def fake_http(
        url: str,
        *,
        method: str = "GET",
        headers: dict[str, str] | None = None,
        payload: Any | None = None,
        raw_body: bytes | None = None,
        timeout: float = 10.0,
    ) -> tuple[int, dict[str, str], str]:
        _ = timeout, raw_body
        path = "/" + url.split("://", 1)[1].split("/", 1)[1]
        auth = (headers or {}).get("Authorization", "")
        if not auth:
            return 401, {}, json.dumps({"error": "Auth required", "code": "unauthorized"})

        mode = state["modes"][-1]
        if path == "/api/workspace/authority/retention/policy":
            if method == "GET":
                if state["rolled_back"]:
                    return 200, {}, json.dumps({"retentionPolicyVersion": 1, "minimumGenerations": 100})
                return 200, {}, json.dumps(state["retention"])
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_AUTHORITY_RETENTION_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            state["retention"] = dict(payload)
            return 200, {}, json.dumps(state["retention"])

        if path == "/api/workspace/backup-catalog" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"backups": [], "chainValid": True})
            return 200, {}, json.dumps(
                {
                    "chainValid": True,
                    "backups": [{"backupId": k, "pinned": v} for k, v in state["pins"].items()],
                }
            )

        if path.startswith("/api/workspace/backup-catalog/") and path.endswith("/pin"):
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED"})
            backup_id = path.split("/")[4]
            pinned = method == "POST"
            state["pins"][backup_id] = pinned
            return 200, {}, json.dumps({"backupId": backup_id, "pinned": pinned})

        if path == "/api/memory":
            if method == "GET":
                return 200, {}, json.dumps({"memories": list(state["memories"])})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_MEMORY_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            item = {"id": "mem-rust-1", "memoryId": "mem-rust-1", "content": payload["content"]}
            state["memories"].append(item)
            return 200, {}, json.dumps({"ok": True, "memory": item})

        if path.startswith("/api/memory/") and method == "DELETE":
            target_id = path.rsplit("/", 1)[1]
            before_len = len(state["memories"])
            state["memories"] = [m for m in state["memories"] if m["id"] != target_id]
            return 200, {}, json.dumps({"ok": True, "deleted": before_len - len(state["memories"])})

        if path == "/api/reminders" and method == "POST":
            assert isinstance(payload, dict)
            action = payload.get("action")
            if action == "list":
                return 200, {}, json.dumps({"reminders": list(state["reminders"])})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_REMINDERS_WRITE_NOT_OWNED"})
            if action == "create":
                rem = {"id": "rem-rust-1", "title": payload["title"]}
                state["reminders"].append(rem)
                return 200, {}, json.dumps({"ok": True, "reminder": rem})
            if action == "delete":
                before_len = len(state["reminders"])
                state["reminders"] = [r for r in state["reminders"] if r["id"] != payload["id"]]
                return 200, {}, json.dumps({"ok": True, "deleted": before_len - len(state["reminders"])})

        if path == "/api/workspace/projects":
            if method == "GET":
                return 200, {}, json.dumps({"ok": True, "projects": list(state["projects"])})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            proj = {"id": "proj-rust-1", "name": payload["name"]}
            state["projects"].append(proj)
            return 200, {}, json.dumps({"ok": True, "project": proj})

        if path.startswith("/api/workspace/projects/") and method == "PATCH":
            assert isinstance(payload, dict)
            target_id = path.rsplit("/", 1)[1]
            for proj in state["projects"]:
                if proj["id"] == target_id:
                    proj["name"] = payload["name"]
                    return 200, {}, json.dumps({"ok": True, "project": proj})

        if path == "/api/automation/auto-legacy-1":
            if method == "GET":
                return 200, {}, json.dumps({"ok": True, "automation": {"automationId": "auto-legacy-1", "enabled": state["automation_enabled"]}})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_AUTOMATION_WRITE_NOT_OWNED"})
            if method == "PATCH":
                assert isinstance(payload, dict)
                state["automation_enabled"] = bool(payload["enabled"])
                return 200, {}, json.dumps({"ok": True, "automation": {"automationId": "auto-legacy-1", "enabled": state["automation_enabled"]}})
            if method == "DELETE":
                state["automation_deleted"] = True
                return 200, {}, json.dumps({"ok": True, "deleted": 1})

        if path == "/api/workspace/disaster-recovery/status" and method == "GET":
            return 200, {}, json.dumps(
                {
                    "source": "dr-evidence-ledger",
                    "recoveryPoint": {"backupId": "bk-legacy-1"},
                    "scopes": [{"recoveryPoint": {"backupId": "bk-legacy-1"}}],
                    "cache": {
                        "status": "ok",
                        "entries": 0 if state["rolled_back"] else 1,
                        "pinnedEntries": 0 if state["rolled_back"] else 1,
                    },
                }
            )

        if path == "/api/workspace/disaster-recovery/audit" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_DR_LEDGER_WRITE_NOT_OWNED"})
            state["dr_audit_id"] = "audit-rust-1"
            return 200, {}, json.dumps({"auditId": "audit-rust-1", "targetId": "managed-local", "phase": "completed"})

        if path.startswith("/api/workspace/disaster-recovery/audit/") and path.endswith("/resume") and method == "POST":
            if state["rolled_back"] or not state["dr_audit_id"]:
                return 404, {}, json.dumps({"error": "Audit job not found", "code": "not_found"})
            return 200, {}, json.dumps({"auditId": state["dr_audit_id"], "phase": "completed", "resumed": False})

        if path == "/api/skills" and method == "POST":
            assert isinstance(payload, dict)
            action = payload.get("action")
            if action == "list":
                return 200, {}, json.dumps({"ok": True, "skills": list(state["skills"])})
            if action == "get":
                target = next((s for s in state["skills"] if s["skillId"] == payload["skillId"]), None)
                assert target is not None
                return 200, {}, json.dumps({"ok": True, "skill": target})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_SKILLS_WRITE_NOT_OWNED"})
            if action == "create":
                skill = dict(payload["skill"])
                state["skills"].append(skill)
                return 200, {}, json.dumps({"ok": True, "skill": skill})
            if action == "delete":
                state["skills"] = [s for s in state["skills"] if s["skillId"] != payload["skillId"]]
                return 200, {}, json.dumps({"ok": True, "deleted": True})

        if path == "/api/semantic-cache/status" and method == "GET":
            return 200, {}, json.dumps(
                {
                    "ok": True,
                    "semanticCache": {
                        "items": state["semantic_cache_items"],
                        "hits": state["semantic_cache_hits"],
                    },
                }
            )

        if path == "/api/semantic-cache" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_SEMANTIC_CACHE_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict) and payload.get("action") == "clear"
            state["semantic_cache_items"] = 0
            return 200, {}, json.dumps({"ok": True, "semanticCache": {"items": 0, "hits": 0}})

        if path == "/api/rag/verify-citation" and method == "POST":
            assert isinstance(payload, dict)
            grounded = payload.get("itemId") in state["rag_grounded"]
            return 200, {}, json.dumps({"ok": True, "citation": {"grounded": grounded, "itemId": payload.get("itemId")}})

        if path == "/api/rag/reindex" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_LOCAL_RAG_WRITE_NOT_OWNED"})
            state["rag_grounded"] = {f"memory:{m['id']}" for m in state["memories"]}
            return 200, {}, json.dumps({"ok": True, "memories": len(state["rag_grounded"])})

        if path == "/api/workspace/resilience/snapshot" and method == "GET":
            return 200, {}, json.dumps({"score": state["resilience_score"], "plannedActions": len(state["planned_actions"])})

        if path == "/api/workspace/resilience/journal" and method == "GET":
            return 200, {}, json.dumps(list(state["planned_actions"]))

        if path == "/api/workspace/resilience/assess" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"riskSnapshot": {"riskDigest": "risk-digest-rust-1"}, "resilienceScore": {"generatedAt": "2026-12-07T00:00:00Z"}})

        if path == "/api/workspace/resilience/plan" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"planId": "plan-rust-1", "planDigest": "plan-digest-rust-1"})

        if path == "/api/workspace/exports" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_GENERATED_FILES_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"ok": True, "export": {"exportId": "exp-rust-1"}})

        if path == "/api/workspace/exports/exp-legacy-1/download" and method == "GET":
            return 200, {}, json.dumps({"title": "Legacy Seeded Export", "messages": []})

        if path == "/api/workspace/exports/exp-rust-1/download" and method == "GET":
            return 200, {}, json.dumps({"title": "Native Rust Export", "messages": []})

        if path == "/api/workspace/backup-retirements":
            if method == "GET":
                if state["rolled_back"]:
                    return 200, {}, json.dumps({"jobs": []})
                return 200, {}, json.dumps({"jobs": list(state["retirements"])})
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_RETIREMENT_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            job = {
                "jobId": "retire-rust-1",
                "policyId": payload["policyId"],
                "phase": "requested",
                "reason": payload.get("reason", ""),
            }
            state["retirements"].append(job)
            return 200, {}, json.dumps(job)

        if path.startswith("/api/workspace/backup-retirements/") and method == "GET":
            if state["rolled_back"]:
                return 404, {}, json.dumps({"error": "Not found", "code": "not_found"})
            job_id = path.rsplit("/", 1)[1]
            target_job = next((j for j in state["retirements"] if j["jobId"] == job_id), None)
            assert target_job is not None
            return 200, {}, json.dumps(target_job)

        if path == "/api/workspace/backup-policies/pol-cont-1/continuity" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"policyId": "pol-cont-1", "policyRevision": 2, "failoverEpoch": 0})
            return 200, {}, json.dumps(state["continuity"])

        if path == "/api/workspace/backup-policies/pol-cont-1/promote-primary" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_WRITE_CONTINUITY_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            if payload.get("expectedFailoverEpoch") != state["continuity"]["failoverEpoch"]:
                return 412, {}, json.dumps({"code": "invalid_request", "error": "CAS mismatch"})
            state["continuity"]["policyRevision"] += 1
            state["continuity"]["failoverEpoch"] += 1
            return 200, {}, json.dumps(
                {
                    "status": "promoted",
                    "policyId": "pol-cont-1",
                    "policyRevision": state["continuity"]["policyRevision"],
                    "failoverEpoch": state["continuity"]["failoverEpoch"],
                }
            )

        if path == "/api/workspace/backup-targets/tg-drain-legacy/drain" and method == "GET":
            return 200, {}, json.dumps(state["drains"]["tg-drain-legacy"])

        if path == "/api/workspace/backup-targets/tg-drain-rust/drain":
            if method == "GET":
                if state["rolled_back"] or "tg-drain-rust" not in state["drains"]:
                    return 404, {}, json.dumps({"error": "No drain job", "code": "not_found"})
                return 200, {}, json.dumps(state["drains"]["tg-drain-rust"])
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_DRAIN_WRITE_NOT_OWNED"})
            assert isinstance(payload, dict)
            job = {
                "drainId": "drain-rust-1",
                "targetId": "tg-drain-rust",
                "phase": "draining",
                "reason": payload.get("reason", ""),
            }
            state["drains"]["tg-drain-rust"] = job
            return 200, {}, json.dumps(job)

        if path == "/api/workspace/backup-targets/tg-drain-rust/drain/cancel" and method == "POST":
            job = dict(state["drains"]["tg-drain-rust"])
            job["phase"] = "cancelled"
            state["drains"]["tg-drain-rust"] = job
            return 200, {}, json.dumps(job)

        if path == "/api/workspace/restores" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"ok": True, "restores": []})
            return 200, {}, json.dumps({"ok": True, "restores": list(state["restores"])})

        if path == "/api/workspace/disaster-recovery/drills/restore_legacy01" and method == "GET":
            if state["rolled_back"]:
                return 404, {}, json.dumps({"code": "not_found", "error": "Not found"})
            return 200, {}, json.dumps({"drillId": "restore_legacy01", "result": "success"})

        if path == "/api/workspace/disaster-recovery/drills/run" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED"})
            state["restores"].append({"restoreId": "drill_rust01", "phase": "drilled"})
            return 200, {}, json.dumps(
                {
                    "status": "success",
                    "drillId": "drill_rust01",
                    "proof": {"schema": "dr-readiness-proof-v1", "cleanupCompleted": True},
                }
            )

        if path == "/api/workspace/backups" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"ok": True, "backupId": "backup_rust01"})

        if path == "/api/workspace/backup-rebalances?policyId=pol-rep-1" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"rebalances": []})
            return 200, {}, json.dumps({"rebalances": list(state["rebalances"])})

        if path == "/api/workspace/backup-rebalances" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_REPLICATION_WRITE_NOT_OWNED"})
            state["rebalances"].append(
                {
                    "jobId": "rebalance_rust01",
                    "policyId": "pol-rep-1",
                    "backupId": "bk-rep-1",
                    "sourceTargetId": "tg-rep-src",
                    "destTargetId": "tg-rep-dst",
                    "phase": "complete",
                    "bytesTransferred": 31,
                }
            )
            return 200, {}, json.dumps({"status": "completed", "jobsCreated": 1})

        if path == "/api/workspace/retention/preview" and method == "POST":
            if state["rolled_back"]:
                return 404, {}, json.dumps({"code": "not_found", "error": "Policy not found"})
            return 200, {}, json.dumps({"retentionRunId": "ret-run-rust-1", "keep": ["bk-legacy-1"], "trash": []})

        if path == "/api/workspace/retention/apply" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_RETENTION_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"applied": {"retentionRunId": "ret-run-rust-1", "trashed": []}})

        if path == "/api/workspace/resilience/waves" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"schedule": None, "waves": [], "actions": []})
            return 200, {}, json.dumps({"schedule": {"scheduleId": "sched-legacy-1"}, "waves": [], "actions": []})

        if path == "/api/workspace/resilience/capacity-forecast" and method == "GET":
            if state["rolled_back"]:
                return 200, {}, json.dumps({"horizonDays": 90, "targets": []})
            return 200, {}, json.dumps({"horizonDays": 90, "targets": [{"targetId": "managed-local", "forecastId": "fc-legacy-1"}]})

        if path == "/api/workspace/resilience/waves/admit" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"scheduleId": "sched-legacy-1", "admitted": []})

        if path == "/api/workspace/resilience/coordination-plan" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"riskDigest": "risk-digest-rust-1", "waves": []})

        if path == "/api/workspace/backup-policies/pol-run-1/run" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED"})
            import sqlite3

            rt_root = Path(state["runtime_root"])
            run_plan_file = rt_root / ".backup-run-plans" / "pol-run-1" / "rust-slot.json"
            run_plan_file.parent.mkdir(parents=True, exist_ok=True)
            run_plan_file.write_text('{"policyId":"pol-run-1","backupId":"bk_pol_rust01"}\n', encoding="utf-8")
            idx_conn = sqlite3.connect(str(rt_root / ".backup-index" / "index.sqlite3"))
            try:
                idx_conn.execute(
                    """
                    INSERT INTO committed_snapshots(
                        target_id, policy_id, backup_id, root_digest, snapshot_kind, committed_at
                    ) VALUES ('tg-run-1', 'pol-run-1', 'bk_pol_rust01', 'root-rust-1', 'full', '2026-12-07T00:00:00Z')
                    """
                )
                idx_conn.commit()
            finally:
                idx_conn.close()
            state["backup_runs"].append(
                {
                    "runId": "run_rust01",
                    "policyId": "pol-run-1",
                    "phase": "complete",
                    "backupId": "bk_pol_rust01",
                }
            )
            return 200, {}, json.dumps(
                {
                    "runId": "run_rust01",
                    "policyId": "pol-run-1",
                    "phase": "complete",
                    "backupId": "bk_pol_rust01",
                    "storageProtocol": "object-set-v1",
                    "size": 512,
                }
            )

        if path == "/api/workspace/backup-runs?policyId=pol-run-1" and method == "GET":
            return 200, {}, json.dumps({"runs": list(state["backup_runs"])})

        if path == "/api/workspace/restores/from-target" and method == "POST":
            if mode != "python_disabled":
                return 409, {}, json.dumps({"code": "NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED"})
            return 200, {}, json.dumps({"restoreId": "restore_remote_rust01", "phase": "planned"})

        if path.startswith("/api/traces/") and path.endswith("/export.json") and method == "GET":
            tid = path.split("/")[3]
            return 200, {}, json.dumps({**state["traces"][tid], "_export": {"schemaVersion": "trace-export.v1"}})

        if path.startswith("/api/traces/") and method == "GET":
            tid = path.split("/")[3]
            return 200, {}, json.dumps({"ok": True, "trace": state["traces"][tid]})

        if path == "/api/budget" and method == "GET":
            return 200, {}, json.dumps(
                {
                    "ok": True,
                    "budget": {
                        "today": {
                            "promptTokens": state["budget_prompt_tokens"],
                            "modelCalls": state["budget_model_calls"],
                        }
                    },
                }
            )

        if path == "/api/tool-policy" and method == "GET":
            return 200, {}, json.dumps({"ok": True, "audit": [{"tool": "legacy_tool"}]})

        if path == "/api/file-reader" and method == "POST":
            assert isinstance(payload, dict)
            fid = str(payload["fileId"])
            return 200, {}, json.dumps({"ok": True, "chunks": [{"index": 1, "text": state["files"][fid]}]})

        if path == "/api/file-text" and method == "POST":
            rust_fid = "fedcba9876543210fedcba9876543210"
            state["files"][rust_fid] = "Native Rust uploaded file content"
            return 200, {}, json.dumps({"files": [{"fileId": rust_fid, "name": "rust-cutover.txt"}], "errors": []})

        if path == "/api/chat" and method == "POST":
            state["traces"]["trace-rust-1"] = {"traceId": "trace-rust-1"}
            state["budget_prompt_tokens"] += 15
            state["budget_model_calls"] += 1
            return 200, {}, json.dumps({"type": "done", "diagnostics": {"traceId": "trace-rust-1"}}) + "\n"

        if path == "/api/media" and method == "GET":
            return 200, {}, json.dumps({"ok": True, "media": [{"mediaId": "media-legacy-1", "title": "Legacy Media Item"}]})

        if path == "/api/media/media-legacy-1" and method == "GET":
            return 200, {}, json.dumps({"ok": True, "media": {"mediaId": "media-legacy-1", "title": "Legacy Media Item"}})

        if path == "/api/media/media-legacy-1/segments" and method == "GET":
            return 200, {}, json.dumps({"ok": True, "segments": [{"type": "caption", "text": "Legacy media caption"}]})

        if path == "/api/scheduler" and method == "GET":
            return 200, {}, json.dumps(
                {
                    "ok": True,
                    "scheduler": {"deadLetterQueue": {"count": 1}},
                    "deadLetters": [{"id": "dlq-legacy-1", "reason": "legacy-shed"}],
                }
            )

        if path == "/api/gateway/status" and method == "GET":
            if mode != "python_disabled":
                return 200, {}, json.dumps({"ok": True, "gateway": {"requestQueue": {"ported": False}}})
            return 200, {}, json.dumps(
                {
                    "ok": True,
                    "gateway": {
                        "requestQueue": {"enabled": True, "counts": {"pending": 1}},
                        "scheduler": {"deadLetterQueue": {"count": 1}},
                    },
                }
            )

        if path == "/api/workspace/backup-mirrors" and method == "GET":
            if mode != "python_disabled":
                return 503, {}, json.dumps({"code": "GO_CONTROL_PROXY_NOT_READY", "error": "not mounted"})
            return 200, {}, json.dumps({"mirrors": []})

        if path == "/api/workspace/resilience/optimizer" and method == "GET":
            return 200, {}, json.dumps({"recommendations": []})

        raise AssertionError(f"Unhandled mocked request: {method} {path}")

    monkeypatch.setattr(verifier, "GatewayProcess", _FakeGateway)
    monkeypatch.setattr(verifier, "_http_request", fake_http)

    out_path = tmp_path / "out" / "rust-store-cutover.json"
    code = verifier.main(
        [
            "--binaries-dir",
            str(bins),
            "--static-dir",
            str(static_dir),
            "--windows",
            "--out",
            str(out_path),
        ]
    )
    assert code == 0
    assert state["modes"] == [
        "python_authoritative",
        "python_disabled",
        "python_disabled",
        "python_disabled",
    ]
    assert state["stopped"] == 4
    report = json.loads(out_path.read_text(encoding="utf-8"))
    assert report["schema"] == verifier.SCHEMA
    assert report["ok"] is True
    assert report["status"] == "PASS"
    assert report["mechanicalDenialsVerified"] == 40
    assert set(report["domains"]) == set(verifier.SUPPORTED_DOMAINS)


def test_main_fails_closed_on_missing_gateway_binary_or_static_ui(tmp_path: Path) -> None:
    bins = tmp_path / "bin"
    static_dir = tmp_path / "static"
    bins.mkdir()
    static_dir.mkdir()
    out_path = tmp_path / "out.json"

    assert verifier.main(["--binaries-dir", str(bins), "--static-dir", str(static_dir), "--posix", "--out", str(out_path)]) == 1
    (bins / "deepseek-gateway").write_bytes(b"gw")
    assert verifier.main(["--binaries-dir", str(bins), "--static-dir", str(static_dir), "--posix", "--out", str(out_path)]) == 1
    assert not out_path.exists()

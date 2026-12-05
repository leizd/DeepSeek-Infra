"""Tests for `scripts/verify_native_rust_store_cutover.py`."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

import pytest

from deepseek_infra.infra.automation import registry as automation_registry
from deepseek_infra.infra.data import memory, projects, reminders
from deepseek_infra.infra.rag import local_rag
from deepseek_infra.infra.workspace import authority_retention
from scripts import native_workspace_store_cutover as cutover
from scripts import verify_native_rust_store_cutover as verifier


def test_seed_legacy_stores_writes_real_stores_denies_under_python_disabled_and_restores_globals(
    tmp_path: Path,
) -> None:
    before = {
        "auth_ret": authority_retention.AUTHORITY_RETENTION_DIR,
        "mem_dir": memory.MEMORY_DIR,
        "mem_file": memory.MEMORY_FILE,
        "rem_dir": reminders.REMINDERS_DIR,
        "rem_file": reminders.REMINDERS_FILE,
        "proj_dir": projects.PROJECTS_DIR,
        "auto_dir": automation_registry.AUTOMATION_DIR,
        "rag_dir": local_rag.LOCAL_RAG_DIR,
        "rag_db": local_rag.LOCAL_RAG_DB,
        "mode": os.environ.get("DEEPSEEK_RUNTIME_MODE"),
    }

    legacy_root = tmp_path / "legacy-seed"
    seeded = verifier.seed_legacy_stores(legacy_root)

    assert seeded["mechanicalDenialsVerified"] == 6
    assert (legacy_root / ".backup-authority-retention" / "policy.json").is_file()
    assert (legacy_root / ".backups" / "catalog" / "catalog-v1.jsonl").is_file()
    assert (legacy_root / ".memory" / "memories.json").is_file()
    assert (legacy_root / ".reminders" / "reminders.json").is_file()
    assert (legacy_root / ".projects" / str(seeded["projectId"]) / "project.json").is_file()
    assert (legacy_root / ".automation" / "automations.json").is_file()

    assert authority_retention.AUTHORITY_RETENTION_DIR == before["auth_ret"]
    assert memory.MEMORY_DIR == before["mem_dir"]
    assert memory.MEMORY_FILE == before["mem_file"]
    assert reminders.REMINDERS_DIR == before["rem_dir"]
    assert reminders.REMINDERS_FILE == before["rem_file"]
    assert projects.PROJECTS_DIR == before["proj_dir"]
    assert automation_registry.AUTOMATION_DIR == before["auto_dir"]
    assert local_rag.LOCAL_RAG_DIR == before["rag_dir"]
    assert local_rag.LOCAL_RAG_DB == before["rag_db"]
    assert os.environ.get("DEEPSEEK_RUNTIME_MODE") == before["mode"]


def test_seed_legacy_stores_falls_back_when_optional_project_deps_missing(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    real_import = verifier.importlib.import_module

    def fake_import(name: str, package: str | None = None) -> Any:
        if name == "deepseek_infra.infra.data.projects":
            raise ModuleNotFoundError("No module named 'defusedxml'")
        return real_import(name, package)

    monkeypatch.setattr(verifier.importlib, "import_module", fake_import)
    legacy_root = tmp_path / "legacy-bare"
    seeded = verifier.seed_legacy_stores(legacy_root)
    assert seeded["mechanicalDenialsVerified"] == 6
    assert (legacy_root / ".projects" / str(seeded["projectId"]) / "project.json").is_file()
    assert (legacy_root / ".automation" / "automations.json").is_file()


def test_transfer_s0_stores_round_trip_duplicate_refusal_and_rollback(tmp_path: Path) -> None:
    legacy_root = tmp_path / "legacy"
    runtime_root = tmp_path / "runtime"
    staging_dir = tmp_path / "staging"

    verifier.seed_legacy_stores(legacy_root)
    transferred = verifier.transfer_s0_stores(legacy_root, runtime_root, staging_dir)

    for store_id in ("authority_retention_store", "backup_catalog_store"):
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
    }

    class _FakeGateway:
        def __init__(self, **kwargs: Any) -> None:
            self.runtime_mode = kwargs["runtime_mode"]
            self.runtime_root = kwargs["runtime_root"]
            self.base_url = "http://127.0.0.1:49999"

        def __enter__(self) -> _FakeGateway:
            state["modes"].append(self.runtime_mode)
            if state["reminders"] is None:
                rem_items = json.loads((self.runtime_root / ".reminders" / "reminders.json").read_text(encoding="utf-8"))
                state["reminders"] = [{"id": str(item["id"]), "title": item["title"]} for item in rem_items]
            if state["projects"] is None:
                proj_files = list((self.runtime_root / ".projects").glob("*/project.json"))
                proj_data = json.loads(proj_files[0].read_text(encoding="utf-8"))
                state["projects"] = [{"id": str(proj_data["id"]), "name": str(proj_data["name"])}]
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
        timeout: float = 10.0,
    ) -> tuple[int, dict[str, str], str]:
        _ = timeout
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
    assert report["mechanicalDenialsVerified"] == 6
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

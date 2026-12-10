"""Workspace behavior retained by the offline compatibility service."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from deepseek_infra.core import config
from deepseek_infra.core.errors import AppError
from deepseek_infra.infra.workspace import mutation_gate


def test_saved_items_edge_cases(tmp_settings: Path) -> None:
    from deepseek_infra.infra.workspace import saved_items

    # missing item update
    with pytest.raises(AppError) as exc:
        saved_items.update_saved_item("proj-1", "missing-id", {"title": "new"})
    assert "not found" in str(exc.value).lower()

    # missing item require
    with pytest.raises(AppError) as exc2:
        saved_items.require_saved_item("proj-1", "missing-id")
    assert "not found" in str(exc2.value).lower()

    # corrupted store json
    p_path = tmp_settings / ".projects" / "proj-1"
    p_path.mkdir(parents=True, exist_ok=True)
    store = p_path / "saved-items.json"
    store.write_text(json.dumps({"items": "not-a-list"}), encoding="utf-8")
    assert saved_items._load_items("proj-1") == []

    # invalid elements in items
    store.write_text(
        json.dumps(
            {"items": ["not-a-dict", {"createdAtMs": "bad", "savedId": ""}, {"savedId": "s1", "title": "T", "type": "chat_snippet"}]}
        ),
        encoding="utf-8",
    )
    items = saved_items._load_items("proj-1")
    assert len(items) == 1
    assert items[0]["savedId"] == "s1"


def test_home_and_projects_edge_cases(tmp_settings: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from deepseek_infra.infra.workspace import home, projects
    from deepseek_infra.infra.data import projects as legacy_projects

    # home with empty project id and failing loaders
    def failing_loader(_p: str) -> list[dict[str, Any]]:
        raise RuntimeError("boom")

    res = home._collect_project_items(["", "valid-p1"], failing_loader)
    assert res == []

    res_runs = home._collect_skill_runs(["", "valid-p1"])
    assert res_runs == []

    # projects edge cases
    monkeypatch.setattr(legacy_projects, "list_projects", lambda: [{"id": "proj-1"}, {"id": "proj-2"}])
    monkeypatch.setattr(legacy_projects, "require_project", lambda pid: {"id": pid, "name": "P", "createdAt": 100} if pid == "proj-1" else (_ for _ in ()).throw(RuntimeError("fail")))

    projs = projects.list_projects()
    assert len(projs) == 1

    # rename project with empty name
    monkeypatch.setattr(legacy_projects, "require_project", lambda pid: {"id": pid, "name": "Old", "createdAt": 100, "updatedAt": 100})
    monkeypatch.setattr(legacy_projects, "write_project", lambda _p: None)
    renamed = projects.rename_project("proj-1", "   ", description="New desc")
    assert renamed["name"] == "Old"
    assert renamed["description"] == "New desc"

    # _coerce_timestamp_ms with invalid types
    assert projects._coerce_timestamp_ms("invalid", default=999) == 999
    assert projects._coerce_timestamp_ms(-5, default=999) == 999

    # safe artifacts / saved items / memories error fallbacks
    monkeypatch.setattr("deepseek_infra.infra.workspace.saved_items.list_saved_items", lambda _p: (_ for _ in ()).throw(RuntimeError("err")))
    assert projects._safe_saved_items("proj-1") == []

    monkeypatch.setattr("deepseek_infra.infra.workspace.artifacts.list_artifacts", lambda _p: (_ for _ in ()).throw(RuntimeError("err")))
    assert projects._safe_artifacts("proj-1") == []

    monkeypatch.setattr("deepseek_infra.infra.data.memory.load_memories", lambda: (_ for _ in ()).throw(RuntimeError("err")))
    assert projects._project_memories("proj-1") == []


def test_mutation_gate_fence_generation_and_path_resolution(tmp_settings: Path) -> None:
    root = tmp_settings
    assert mutation_gate.read_generation(root) == 0
    with mutation_gate.exclusive_gate(root):
        with mutation_gate.exclusive_gate(root):
            assert mutation_gate.bump_generation(root) == 1
    assert mutation_gate.read_generation(root) == 1
    with mutation_gate.mutation_scope(root=root):
        assert mutation_gate.read_generation(root) == 2
    assert mutation_gate.read_generation(root) == 3

    fence = {"schemaVersion": 1, "restoreId": "restore-owner", "phase": "preparing"}
    mutation_gate.write_fence(fence, root)
    assert mutation_gate.read_fence(root) == fence
    mutation_gate.assert_mutation_allowed("restore-owner", root)
    with pytest.raises(AppError, match="fenced"):
        mutation_gate.assert_mutation_allowed("peer", root)
    with pytest.raises(AppError, match="another transaction"):
        mutation_gate.clear_fence("wrong-owner", root)
    assert mutation_gate.clear_fence("restore-owner", root) is True
    assert mutation_gate.clear_fence("restore-owner", root) is False

    mutation_gate.fence_path(root).write_text("[]", encoding="utf-8")
    assert mutation_gate.read_fence(root) is None
    mutation_gate.fence_path(root).write_text("{", encoding="utf-8")
    with pytest.raises(AppError, match="unreadable"):
        mutation_gate.read_fence(root)
    mutation_gate.fence_path(root).unlink()
    assert mutation_gate.workspace_root_for_path(config.MEMORY_FILE) == config.MEMORY_DIR.parent
    arbitrary = tmp_settings / "external" / "item.json"
    assert mutation_gate.workspace_root_for_path(arbitrary) == arbitrary.parent

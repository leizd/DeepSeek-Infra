"""Tests for the report assembled after all parallel Rust Cloud jobs pass."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
import yaml

from scripts.collect_rust_cloud_checks import CHECK_LANES, collect_checks

REVISION = "a" * 40
RUN_ID = "12345"


def context(**changes: object) -> dict[str, object]:
    return {
        "schemaVersion": 2, "version": "5.0.0", "testedRevision": REVISION,
        "sourceTreeDirty": False, "capturedAt": "2026-12-11T06:07:35Z",
        "generator": "scripts/capture_evidence_context.py", "repository": "example/infra",
        "workflowRunId": RUN_ID, "workflowAttempt": 1, "eventName": "push",
        "ref": "refs/heads/codex/rust-cloud/test", **changes,
    }


@pytest.fixture
def parts(tmp_path: Path) -> dict[str, Path]:
    downloads = tmp_path / "downloads"
    result = {}
    for lane in CHECK_LANES:
        part = downloads / f"rust-cloud-check-{lane}-{REVISION}"
        part.mkdir(parents=True)
        (part / "source-context.json").write_text(json.dumps(context()), encoding="utf-8")
        (part / "storage.json").write_text(json.dumps({"mode": lane}), encoding="utf-8")
        result[lane] = part
    return result


def test_collect_checks_preserves_report_paths(parts: dict[str, Path]) -> None:
    downloads = parts["workspace"].parent
    out = downloads.parent / "out"
    (parts["workspace"] / "tests.log").touch()
    signing = parts["agent"] / "agent-signing-process"
    signing.mkdir()
    (signing / "go-producer.log").touch()
    collect_checks(downloads, out, revision=REVISION, run_id=RUN_ID)
    assert (out / "tests.log").is_file()
    assert (out / "agent-signing-process/go-producer.log").is_file()
    assert (out / "source-context.json").is_file()
    for lane in CHECK_LANES:
        assert json.loads((out / "lanes" / lane / "storage.json").read_text(encoding="utf-8"))["mode"] == lane


@pytest.mark.parametrize("changes", [{"testedRevision": "b" * 40}, {"workflowRunId": "34567"}])
def test_collect_checks_rejects_foreign_evidence(parts: dict[str, Path], changes: dict[str, object]) -> None:
    downloads = parts["media-reads"].parent
    path = parts["media-reads"] / "source-context.json"
    path.write_text(json.dumps(context(**changes)), encoding="utf-8")
    with pytest.raises(ValueError, match="media-reads report does not belong"):
        collect_checks(downloads, downloads.parent / "out", revision=REVISION, run_id=RUN_ID)


def test_collect_checks_rejects_missing_lane(parts: dict[str, Path]) -> None:
    downloads = parts["agent"].parent
    parts["agent"].rename(downloads / "unused")
    with pytest.raises(ValueError, match="invalid evidence source context"):
        collect_checks(downloads, downloads.parent / "out", revision=REVISION, run_id=RUN_ID)


def test_collect_checks_rejects_duplicate_reports(parts: dict[str, Path]) -> None:
    (parts["media-reads"] / "receipt.json").touch()
    (parts["media-writes"] / "receipt.json").touch()
    downloads = parts["workspace"].parent
    with pytest.raises(ValueError, match="duplicate Rust Cloud report"):
        collect_checks(downloads, downloads.parent / "out", revision=REVISION, run_id=RUN_ID)


def test_workflow_matrix_matches_report_lanes() -> None:
    path = Path(__file__).resolve().parents[1] / ".github/workflows/rust-cloud.yml"
    jobs = yaml.safe_load(path.read_text(encoding="utf-8"))["jobs"]
    lanes = jobs["rust-cloud"]["strategy"]["matrix"]["include"]
    assert {lane["mode"] for lane in lanes} == {*CHECK_LANES, "coverage"}
    assert {lane["mode"] for lane in lanes if lane["process"]} == {"media-reads", "media-writes", "agent"}
    assert jobs["rust-checks"]["needs"] == "rust-cloud"

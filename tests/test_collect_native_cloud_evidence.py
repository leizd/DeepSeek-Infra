"""Tests for `scripts/collect_native_cloud_evidence.py`."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from deepseek_infra.infra.native_runtime import authority
from scripts import assemble_native_5_0_evidence as assembler
from scripts import collect_native_cloud_evidence as collector
from scripts import native_runtime_evidence as validator


ROOT = Path(__file__).resolve().parents[1]
CURRENT_RELEASE = (ROOT / "VERSION").read_text(encoding="utf-8").strip()


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8", newline="\n")
    return path


def _go_profile(covered: int, total: int) -> str:
    uncovered = total - covered
    lines = ["mode: set"]
    if covered > 0:
        lines.append(f"github.com/leizd/DeepSeek-Infra/go/internal/store/a.go:1.1,10.2 {covered} 1")
    if uncovered > 0:
        lines.append(f"github.com/leizd/DeepSeek-Infra/go/internal/store/b.go:1.1,5.2 {uncovered} 0")
    return "\n".join(lines) + "\n"


def _build_downloads(tmp_path: Path, *, head: str = "a" * 40, release: str = CURRENT_RELEASE) -> tuple[Path, Path, Path]:
    (tmp_path / "VERSION").write_text(f"{release}\n", encoding="utf-8", newline="\n")
    ownership = _write_json(
        tmp_path / "release" / "native_runtime_ownership_v1.json",
        {
            "domains": [
                {"id": "policy_crud", "plane": "control", "current_owner": "go", "target_owner": "go", "production": True},
                {"id": "memory_store", "plane": "data", "current_owner": "rust", "target_owner": "rust", "production": True},
                {"id": "frontend_spa", "plane": "client", "current_owner": "typescript", "target_owner": "typescript", "production": True},
                {"id": "offline_eval_oracle", "plane": "reference", "current_owner": "python", "target_owner": "python", "production": False},
            ]
        },
    )

    dl = tmp_path / "artifacts" / "downloads"
    all_ci_jobs = sorted({job for jobs in collector.GATE_REQUIRED_CI_JOBS.values() for job in jobs}) + [
        "docker",
        "native-go",
        "native-go-race",
        "native-go-android",
        "native-s3-transport",
        "rust-coverage",
        "test (3.12)",
    ]
    _write_json(
        dl / "ci-runs.json",
        {
            "runs": [
                {
                    "workflow": "ci.yml",
                    "runId": 50001,
                    "headSha": head,
                    "conclusion": "success",
                    "jobs": [{"name": j, "conclusion": "success"} for j in all_ci_jobs],
                },
                {
                    "workflow": "rust-cloud.yml",
                    "runId": 50002,
                    "headSha": head,
                    "conclusion": "success",
                    "jobs": [{"name": "rust-full", "conclusion": "success"}],
                },
                {
                    "workflow": "native-windows-cloud.yml",
                    "runId": 50003,
                    "headSha": head,
                    "conclusion": "success",
                    "jobs": [
                        {"name": "windows-app", "conclusion": "success"},
                        {"name": "macos-product (amd64)", "conclusion": "success"},
                        {"name": "macos-product (arm64)", "conclusion": "success"},
                    ],
                },
                {
                    "workflow": "native-android-cloud.yml",
                    "runId": 50004,
                    "headSha": head,
                    "conclusion": "success",
                    "jobs": [
                        {"name": "package", "conclusion": "success"},
                        {"name": "device (34)", "conclusion": "success"},
                    ],
                },
            ]
        },
    )

    go_def = dl / "go-coverage-profile-1.27.1" / "coverage.out"
    go_def.parent.mkdir(parents=True, exist_ok=True)
    go_def.write_text(_go_profile(191, 200), encoding="utf-8", newline="\n")  # 95.5%

    go_and = dl / "go-android-coverage-profile-1.27.1" / "android-coverage.out"
    go_and.parent.mkdir(parents=True, exist_ok=True)
    go_and.write_text(_go_profile(190, 200), encoding="utf-8", newline="\n")  # 95.0%

    _write_json(
        dl / "rust-coverage" / "rust-coverage.json",
        {
            "schemaVersion": "rust-coverage.v1",
            "status": "PASS",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "coverage": {"lines": {"percent": 81.4, "covered": 8140, "count": 10000}},
            "rustTestCount": 2010,
        },
    )
    _write_json(
        dl / "python-coverage" / "coverage.json",
        {"totals": {"percent_covered": 95.6, "covered_lines": 9560, "num_statements": 10000}},
    )
    _write_json(
        dl / "rust-sidecar-performance" / "rust-sidecar-performance.json",
        {"status": "PASS", "testedRevision": head, "sourceTreeDirty": False},
    )

    default_img = dl / f"native-default-image-{head}"
    _write_json(
        default_img / "full-stack-zero-invariants.json",
        {
            "schema": "native-zero-invariant-measurement-v1",
            "topologyMode": "full_stack",
            "authorityMode": "python_disabled",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "measurements": {
                inv: {
                    "value": 0,
                    "samples": 5,
                    "workload_operations": 90,
                    "evidence": {
                        "pythonProcessesObserved": [],
                        "succeeded": {c: 5 for c in assembler.REQUIRED_PARITY_COUNTERS},
                    },
                }
                for inv in validator.REQUIRED_ZERO_INVARIANTS
            },
        },
    )
    _write_json(
        default_img / "control-domain-cutover.json",
        {
            "schema": "native-control-domain-cutover-v1",
            "status": "PASS",
            "sourceContext": {"testedRevision": head, "sourceTreeDirty": False},
            "domains": {"policy": {"ok": True}, "target": {"ok": True}},
            "additionalControlDomains": {
                "status": "PASS",
                "domains": {d: {"ok": True} for d in assembler.REQUIRED_GO_CONTROL_DOMAINS if d not in ("policy", "target")},
            },
        },
    )
    _write_json(
        default_img / "rust-store-cutover.json",
        {
            "schema": "native-rust-store-cutover-v1",
            "ok": True,
            "status": "PASS",
            "sourceContext": {"testedRevision": head, "sourceTreeDirty": False},
            "mechanicalDenialsVerified": len(authority.RUST_DATA_DOMAINS),
            "domains": {d: {"ok": True} for d in authority.RUST_DATA_DOMAINS},
        },
    )
    _write_json(
        default_img / "native-package-bundle.json",
        {
            "status": "PASS",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "zeroPythonBundleVerified": True,
            "zeroPythonArchiveVerified": True,
            "boot": {"booted": True},
        },
    )
    _write_json(
        dl / "native-s3-e2e" / "native-provider-recovery.json",
        {
            "schema": "native-s3-provider-recovery-e2e-v1",
            "ok": True,
            "status": "PASS",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "steps": [
                {"name": name, "exitCode": 0, "passedCases": sorted(cases)}
                for name, cases in assembler.REQUIRED_CASES.items()
            ],
        },
    )
    _write_json(
        dl / f"native-windows-platform-{head}" / "result.json",
        {
            "status": "PASS",
            "sourceCommit": head,
            "platform": "windows-amd64-webview2",
            "originalFileRetainedAfterAppRestart": True,
            "firstWindowCloseStoppedNativeTree": True,
            "secondWindowCloseStoppedNativeTree": True,
        },
    )
    _write_json(
        dl / f"native-macos-product-amd64-{head}" / "result.json",
        {
            "status": "PASS",
            "sourceCommit": head,
            "architecture": "amd64",
            "productionPythonObserved": False,
            "originalFileRetainedAfterAppRestart": True,
            "firstGracefulShutdownStoppedOriginalNativeTree": True,
            "secondGracefulShutdownStoppedOriginalNativeTree": True,
        },
    )
    _write_json(
        dl / f"native-macos-product-arm64-{head}" / "result.json",
        {
            "status": "PASS",
            "sourceCommit": head,
            "architecture": "arm64",
            "productionPythonObserved": False,
            "originalFileRetainedAfterAppRestart": True,
            "firstGracefulShutdownStoppedOriginalNativeTree": True,
            "secondGracefulShutdownStoppedOriginalNativeTree": True,
        },
    )
    _write_json(
        dl / f"native-android-device-api34-{head}" / "result.json",
        {
            "status": "PASS",
            "sourceCommit": head,
            "deviceExecutionVerified": True,
            "arm64DeviceExecutionVerified": False,
            "apkPythonEntries": [],
            "custodyFixtureInProduct": False,
            "emulatorABI": "x86_64",
        },
    )
    _write_json(
        dl / f"native-android-arm64-device-{head}" / "result.json",
        {
            "status": "PASS",
            "sourceCommit": head,
            "testedRevision": head,
            "sourceTreeDirty": False,
            "deviceExecutionVerified": True,
            "arm64DeviceExecutionVerified": True,
            "apkPythonEntries": [],
            "custodyFixtureInProduct": False,
            "deviceABI": "arm64-v8a",
        },
    )
    return ownership, dl, tmp_path / "artifacts" / "normalized"


def test_collect_and_assemble_reaches_delivered_from_raw_cloud_downloads(tmp_path: Path) -> None:
    head = "7" * 40
    ownership, dl, norm = _build_downloads(tmp_path, head=head)
    out = tmp_path / "artifacts" / "assembled.json"

    code = collector.main(
        [
            "--root",
            str(tmp_path),
            "--downloads-dir",
            str(dl),
            "--normalized-dir",
            str(norm),
            "--exact-head",
            head,
            "--release",
            CURRENT_RELEASE,
            "--ownership",
            str(ownership),
            "--out",
            str(out),
        ]
    )
    assert code == 0
    doc = json.loads(out.read_text(encoding="utf-8"))
    assert doc["status"] == "DELIVERED"
    assert doc["blockers"] == []
    assert set(doc["gates"]) == set(validator.REQUIRED_GATES)
    assert set(doc["platforms"]) == set(assembler.REQUIRED_PLATFORMS)
    assert doc["gates"]["coverage"]["metrics"]["goDefaultPercent"] == 95.5
    assert doc["gates"]["coverage"]["metrics"]["goAndroidPercent"] == 95.0
    assert doc["gates"]["coverage"]["metrics"]["rustLinePercent"] == 81.4
    assert doc["gates"]["coverage"]["metrics"]["pythonPercent"] == 95.6


def test_collect_fails_closed_on_skipped_ci_job_and_low_go_coverage(tmp_path: Path) -> None:
    head = "8" * 40
    ownership, dl, norm = _build_downloads(tmp_path, head=head)

    runs_doc = json.loads((dl / "ci-runs.json").read_text(encoding="utf-8"))
    runs_doc["runs"][0]["jobs"].append({"name": "extra-skipped-job", "conclusion": "skipped"})
    _write_json(dl / "ci-runs.json", runs_doc)

    # Drop Android Go statement coverage below 95.0% (188/200 = 94.0%).
    (dl / "go-android-coverage-profile-1.27.1" / "android-coverage.out").write_text(
        _go_profile(188, 200),
        encoding="utf-8",
        newline="\n",
    )

    doc = collector.collect_and_assemble(
        root=tmp_path,
        downloads_dir=dl,
        normalized_dir=norm,
        exact_head=head,
        release=CURRENT_RELEASE,
        ownership_path=ownership,
    )
    assert doc["status"] == "NOT_READY"
    codes = {b["code"] for b in doc["blockers"]}
    assert "GATE_FAILED_EXACT_HEAD_CI" in codes
    assert "COVERAGE_FLOOR_UNMET" in codes

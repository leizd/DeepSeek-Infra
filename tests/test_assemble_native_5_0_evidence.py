"""Tests for `scripts/assemble_native_5_0_evidence.py`."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from deepseek_infra.infra.native_runtime import authority
from scripts import assemble_native_5_0_evidence as assembler
from scripts import native_runtime_evidence as validator


ROOT = Path(__file__).resolve().parents[1]
CURRENT_RELEASE = (ROOT / "VERSION").read_text(encoding="utf-8").strip()


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8", newline="\n")
    return path


def _build_complete_fixture_root(tmp_path: Path, *, head: str = "a" * 40, release: str = CURRENT_RELEASE) -> dict[str, Path]:
    (tmp_path / "VERSION").write_text(f"{release}\n", encoding="utf-8", newline="\n")
    ev_dir = tmp_path / "artifacts" / "ev"

    ownership = _write_json(
        tmp_path / "release" / "native_runtime_ownership_v1.json",
        {
            "domains": [
                {"id": "policy_crud", "plane": "control", "current_owner": "go", "target_owner": "go", "production": True},
                {"id": "memory_store", "plane": "data", "current_owner": "rust", "target_owner": "rust", "production": True},
                {"id": "frontend_spa", "plane": "client", "current_owner": "typescript", "target_owner": "typescript", "production": True},
                {"id": "offline_eval_oracle", "plane": "reference", "current_owner": "python", "target_owner": "python", "production": False},
                {"id": "migration_release_tooling", "plane": "reference", "current_owner": "python", "target_owner": "python", "production": False},
            ]
        },
    )

    zero_meas = {
        inv: {
            "value": 0,
            "samples": 5,
            "workload_operations": 90,
            "evidence": {
                "pythonProcessesObserved": [],
                "succeeded": {counter: 5 for counter in assembler.REQUIRED_PARITY_COUNTERS},
            },
        }
        for inv in validator.REQUIRED_ZERO_INVARIANTS
    }
    zero_invariants = _write_json(
        ev_dir / "full-stack-zero-invariants.json",
        {
            "schema": "native-zero-invariants-v1",
            "topologyMode": "full_stack",
            "authorityMode": "python_disabled",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "measurements": zero_meas,
        },
    )
    control_cutover = _write_json(
        ev_dir / "control-domain-cutover.json",
        {
            "schema": "native-control-domain-cutover-v1",
            "status": "PASS",
            "sourceContext": {"testedRevision": head, "sourceTreeDirty": False},
            "domains": {"policy": {"ok": True}, "target": {"ok": True}},
            "additionalControlDomains": {
                "status": "PASS",
                "domains": {
                    d: {"ok": True}
                    for d in assembler.REQUIRED_GO_CONTROL_DOMAINS
                    if d not in ("policy", "target")
                },
            },
        },
    )
    rust_cutover = _write_json(
        ev_dir / "rust-store-cutover.json",
        {
            "schema": "native-rust-store-cutover-v1",
            "ok": True,
            "status": "PASS",
            "sourceContext": {"testedRevision": head, "sourceTreeDirty": False},
            "mechanicalDenialsVerified": len(authority.RUST_DATA_DOMAINS),
            "domains": {d: {"ok": True} for d in authority.RUST_DATA_DOMAINS},
        },
    )
    provider_recovery = _write_json(
        ev_dir / "native-provider-recovery.json",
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
    package_bundle = _write_json(
        ev_dir / "native-package-bundle.json",
        {
            "status": "PASS",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "zeroPythonBundleVerified": True,
            "zeroPythonArchiveVerified": True,
            "boot": {"booted": True},
        },
    )

    def _simple_gate(name: str, extra: dict[str, Any] | None = None) -> Path:
        body: dict[str, Any] = {
            "status": "PASS",
            "ok": True,
            "testedRevision": head,
            "sourceTreeDirty": False,
        }
        if extra:
            body.update(extra)
        return _write_json(ev_dir / f"{name}.json", body)

    return {
        "ownership_path": ownership,
        "zero_invariants_path": zero_invariants,
        "control_cutover_path": control_cutover,
        "rust_cutover_path": rust_cutover,
        "provider_recovery_path": provider_recovery,
        "package_bundle_path": package_bundle,
        "ci_manifest_path": _simple_gate("ci-manifest"),
        "evidence_assembly_path": _simple_gate("evidence-assembly"),
        "wire_parity_path": _simple_gate("wire-parity"),
        "security_path": _simple_gate("security"),
        "coverage_path": _simple_gate(
            "coverage",
            {
                "goDefaultPercent": 95.4,
                "goAndroidPercent": 95.1,
                "rustLinePercent": 81.2,
                "pythonPercent": 95.7,
            },
        ),
        "fuzz_path": _simple_gate("fuzz"),
        "performance_path": _simple_gate("performance"),
        "windows_path": _simple_gate(
            "windows",
            {
                "platform": "windows-amd64-webview2",
                "originalFileRetainedAfterAppRestart": True,
                "firstWindowCloseStoppedNativeTree": True,
                "secondWindowCloseStoppedNativeTree": True,
            },
        ),
        "macos_intel_path": _simple_gate(
            "macos-intel",
            {
                "architecture": "amd64",
                "productionPythonObserved": False,
                "originalFileRetainedAfterAppRestart": True,
                "firstGracefulShutdownStoppedOriginalNativeTree": True,
                "secondGracefulShutdownStoppedOriginalNativeTree": True,
            },
        ),
        "macos_arm64_path": _simple_gate(
            "macos-arm64",
            {
                "architecture": "arm64",
                "productionPythonObserved": False,
                "originalFileRetainedAfterAppRestart": True,
                "firstGracefulShutdownStoppedOriginalNativeTree": True,
                "secondGracefulShutdownStoppedOriginalNativeTree": True,
            },
        ),
        "android_emulator_path": _simple_gate(
            "android-emulator",
            {
                "deviceExecutionVerified": True,
                "arm64DeviceExecutionVerified": False,
                "apkPythonEntries": [],
                "custodyFixtureInProduct": False,
                "emulatorABI": "x86_64",
            },
        ),
        "android_device_path": _simple_gate(
            "android-arm64-device",
            {
                "deviceExecutionVerified": True,
                "arm64DeviceExecutionVerified": True,
                "apkPythonEntries": [],
                "custodyFixtureInProduct": False,
                "deviceABI": "arm64-v8a",
            },
        ),
    }


def test_assemble_delivers_only_when_every_exact_head_gate_invariant_domain_and_platform_passes(
    tmp_path: Path,
) -> None:
    head = "b" * 40
    paths = _build_complete_fixture_root(tmp_path, head=head)
    out_path = tmp_path / "out" / "evidence.json"

    code = assembler.main(
        [
            "--root",
            str(tmp_path),
            "--exact-head",
            head,
            "--release",
            CURRENT_RELEASE,
            "--ownership",
            str(paths["ownership_path"]),
            "--zero-invariants",
            str(paths["zero_invariants_path"]),
            "--control-cutover",
            str(paths["control_cutover_path"]),
            "--rust-cutover",
            str(paths["rust_cutover_path"]),
            "--provider-recovery",
            str(paths["provider_recovery_path"]),
            "--package-bundle",
            str(paths["package_bundle_path"]),
            "--ci-manifest",
            str(paths["ci_manifest_path"]),
            "--evidence-assembly",
            str(paths["evidence_assembly_path"]),
            "--wire-parity",
            str(paths["wire_parity_path"]),
            "--security",
            str(paths["security_path"]),
            "--coverage",
            str(paths["coverage_path"]),
            "--fuzz",
            str(paths["fuzz_path"]),
            "--performance",
            str(paths["performance_path"]),
            "--windows",
            str(paths["windows_path"]),
            "--macos-intel",
            str(paths["macos_intel_path"]),
            "--macos-arm64",
            str(paths["macos_arm64_path"]),
            "--android-emulator",
            str(paths["android_emulator_path"]),
            "--android-device",
            str(paths["android_device_path"]),
            "--out",
            str(out_path),
        ]
    )
    assert code == 0
    doc = json.loads(out_path.read_text(encoding="utf-8"))
    assert doc["status"] == "DELIVERED"
    assert doc["blockers"] == []
    assert set(doc["gates"]) == set(validator.REQUIRED_GATES)
    assert set(doc["measurements"]) == set(validator.REQUIRED_ZERO_INVARIANTS)
    assert set(doc["platforms"]) == set(assembler.REQUIRED_PLATFORMS)
    validator.validate_native_runtime_evidence(doc, root=tmp_path, current_head=head)


def test_assemble_fails_closed_on_revision_mismatch_dirty_tree_coverage_ownership_and_missing_device(
    tmp_path: Path,
) -> None:
    head = "c" * 40
    paths = _build_complete_fixture_root(tmp_path, head=head)

    # 1. Stale revision on provider recovery.
    stale_prov = json.loads(paths["provider_recovery_path"].read_text(encoding="utf-8"))
    stale_prov["testedRevision"] = "d" * 40
    _write_json(paths["provider_recovery_path"], stale_prov)

    # 2. Dirty tree on security report.
    dirty_sec = json.loads(paths["security_path"].read_text(encoding="utf-8"))
    dirty_sec["sourceTreeDirty"] = True
    _write_json(paths["security_path"], dirty_sec)

    # 3. Coverage below floor (Rust < 80%).
    low_cov = json.loads(paths["coverage_path"].read_text(encoding="utf-8"))
    low_cov["rustLinePercent"] = 79.9
    _write_json(paths["coverage_path"], low_cov)

    # 4. Python-owned domain still present.
    _write_json(
        paths["ownership_path"],
        {"domains": [{"id": "remaining_py_domain", "current_owner": "python"}]},
    )

    # 5. Missing Android ARM64 physical device report.
    paths_missing_device: dict[str, Path | None] = dict(paths)
    paths_missing_device["android_device_path"] = None

    doc = assembler.assemble_native_5_0_evidence(
        root=tmp_path,
        exact_head=head,
        ownership_path=paths_missing_device["ownership_path"],
        zero_invariants_path=paths_missing_device["zero_invariants_path"],
        control_cutover_path=paths_missing_device["control_cutover_path"],
        rust_cutover_path=paths_missing_device["rust_cutover_path"],
        provider_recovery_path=paths_missing_device["provider_recovery_path"],
        package_bundle_path=paths_missing_device["package_bundle_path"],
        ci_manifest_path=paths_missing_device["ci_manifest_path"],
        evidence_assembly_path=paths_missing_device["evidence_assembly_path"],
        wire_parity_path=paths_missing_device["wire_parity_path"],
        security_path=paths_missing_device["security_path"],
        coverage_path=paths_missing_device["coverage_path"],
        fuzz_path=paths_missing_device["fuzz_path"],
        performance_path=paths_missing_device["performance_path"],
        windows_path=paths_missing_device["windows_path"],
        macos_intel_path=paths_missing_device["macos_intel_path"],
        macos_arm64_path=paths_missing_device["macos_arm64_path"],
        android_emulator_path=paths_missing_device["android_emulator_path"],
        android_device_path=paths_missing_device["android_device_path"],
    )
    assert doc["status"] == "NOT_READY"
    codes = {b["code"] for b in doc["blockers"]}
    assert "REVISION_MISMATCH_PROVIDER_RECOVERY" in codes
    assert "DIRTY_TREE_SECURITY" in codes
    assert "COVERAGE_FLOOR_UNMET" in codes
    assert "OWNERSHIP_CUTOVER_INCOMPLETE" in codes
    assert "MISSING_ANDROID_ARM64_DEVICE" in codes
    assert "production_artifact_zero_python" not in doc["gates"]
    assert "native_two_fleet_four_minio" not in doc["gates"]


def test_assemble_fails_closed_when_zero_invariants_observe_python_process(tmp_path: Path) -> None:
    head = "e" * 40
    paths = _build_complete_fixture_root(tmp_path, head=head)
    zero_doc = json.loads(paths["zero_invariants_path"].read_text(encoding="utf-8"))
    zero_doc["measurements"]["pythonProductionHttpRequests"]["evidence"]["pythonProcessesObserved"] = ["python3"]
    _write_json(paths["zero_invariants_path"], zero_doc)

    doc = assembler.assemble_native_5_0_evidence(
        root=tmp_path,
        exact_head=head,
        ownership_path=paths["ownership_path"],
        zero_invariants_path=paths["zero_invariants_path"],
        control_cutover_path=paths["control_cutover_path"],
        rust_cutover_path=paths["rust_cutover_path"],
        provider_recovery_path=paths["provider_recovery_path"],
        package_bundle_path=paths["package_bundle_path"],
        ci_manifest_path=paths["ci_manifest_path"],
        evidence_assembly_path=paths["evidence_assembly_path"],
        wire_parity_path=paths["wire_parity_path"],
        security_path=paths["security_path"],
        coverage_path=paths["coverage_path"],
        fuzz_path=paths["fuzz_path"],
        performance_path=paths["performance_path"],
        windows_path=paths["windows_path"],
        macos_intel_path=paths["macos_intel_path"],
        macos_arm64_path=paths["macos_arm64_path"],
        android_emulator_path=paths["android_emulator_path"],
        android_device_path=paths["android_device_path"],
    )
    assert doc["status"] == "NOT_READY"
    codes = {b["code"] for b in doc["blockers"]}
    assert "ZERO_INVARIANT_FAILED_PYTHONPRODUCTIONHTTPREQUESTS" in codes
    assert "public_http_sse_mcp_a2a_parity" not in doc["gates"]


def test_assemble_rejects_cross_platform_spoofing_and_missing_zero_revision(tmp_path: Path) -> None:
    head = "9" * 40
    paths = _build_complete_fixture_root(tmp_path, head=head)

    zero_doc = json.loads(paths["zero_invariants_path"].read_text(encoding="utf-8"))
    zero_doc.pop("testedRevision", None)
    _write_json(paths["zero_invariants_path"], zero_doc)

    own_doc = json.loads(paths["ownership_path"].read_text(encoding="utf-8"))
    own_doc["domains"].append(
        {"id": "misaligned_domain", "plane": "control", "current_owner": "rust", "target_owner": "go", "production": True}
    )
    _write_json(paths["ownership_path"], own_doc)

    doc = assembler.assemble_native_5_0_evidence(
        root=tmp_path,
        exact_head=head,
        ownership_path=paths["ownership_path"],
        zero_invariants_path=paths["zero_invariants_path"],
        control_cutover_path=paths["control_cutover_path"],
        rust_cutover_path=paths["rust_cutover_path"],
        provider_recovery_path=paths["provider_recovery_path"],
        package_bundle_path=paths["package_bundle_path"],
        ci_manifest_path=paths["ci_manifest_path"],
        evidence_assembly_path=paths["evidence_assembly_path"],
        wire_parity_path=paths["wire_parity_path"],
        security_path=paths["security_path"],
        coverage_path=paths["coverage_path"],
        fuzz_path=paths["fuzz_path"],
        performance_path=paths["performance_path"],
        windows_path=paths["windows_path"],
        macos_intel_path=paths["macos_arm64_path"],
        macos_arm64_path=paths["macos_arm64_path"],
        android_emulator_path=paths["android_emulator_path"],
        android_device_path=paths["android_emulator_path"],
    )
    assert doc["status"] == "NOT_READY"
    codes = {b["code"] for b in doc["blockers"]}
    assert "REVISION_MISMATCH_ZERO_INVARIANTS" in codes
    assert "OWNERSHIP_CUTOVER_INCOMPLETE" in codes
    assert "PLATFORM_FAILED_MACOS_INTEL" in codes
    assert "PLATFORM_FAILED_ANDROID_ARM64_DEVICE" in codes


def test_assemble_on_current_repo_without_artifacts_reports_not_ready() -> None:
    code = assembler.main(["--exact-head", "f" * 40])
    assert code == 1

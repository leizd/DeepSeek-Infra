from __future__ import annotations

import json
from pathlib import Path

from scripts.native_runtime_evidence import (
    REQUIRED_GATES,
    REQUIRED_ZERO_INVARIANTS,
    validate_native_runtime_evidence,
)

ROOT = Path(__file__).resolve().parents[1]
EVIDENCE_PATH = ROOT / "release" / "native_runtime_5_0_evidence_v1.json"
VERSION = (ROOT / "VERSION").read_text(encoding="utf-8").strip()


def test_5_0_evidence_invariants() -> None:
    assert EVIDENCE_PATH.exists()
    evidence = json.loads(EVIDENCE_PATH.read_text(encoding="utf-8"))

    assert evidence["schema_version"] == 1
    assert evidence["release"] == VERSION
    assert evidence["status"] == "DELIVERED"
    assert evidence["blockers"] == []
    assert set(evidence["measurements"]) == set(REQUIRED_ZERO_INVARIANTS)
    assert set(evidence["gates"]) == set(REQUIRED_GATES)
    assert set(evidence["platforms"]) == {
        "linux_bundle",
        "windows_webview2",
        "macos_intel",
        "macos_arm64",
        "android_emulator",
        "android_arm64_device",
    }
    assert evidence["provenance"]["release_tag"] == f"v{VERSION}"
    validate_native_runtime_evidence(evidence, root=ROOT)

    assert "invariants" not in evidence
    invariants = evidence["required_invariants"]
    assert invariants["pythonProductionHttpRequests"] == 0
    assert invariants["pythonProductionMutations"] == 0
    assert invariants["pythonProductionSchedulerRuns"] == 0
    assert invariants["pythonProductionStorageWrites"] == 0
    assert invariants["pythonProductionFederationSigns"] == 0
    assert invariants["sharedDatabaseWrites"] == 0
    assert invariants["crossLanguageCgoAllocations"] == 0

    assert "topology" not in evidence
    topology = evidence["target_topology"]
    assert topology["public_listener"]["runtime"] == "rust"
    assert topology["control_plane"]["runtime"] == "go"
    assert topology["control_plane"]["cgo_enabled"] is False
    assert topology["worker_plane"]["runtime"] == "rust"

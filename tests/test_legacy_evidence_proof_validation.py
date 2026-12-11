"""Retained validation tests for archived backup evidence formats."""
from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path
from typing import Any, cast

import pytest

from deepseek_infra.infra.diagnostics import evidence_proof


def test_evidence_proof_invalid_and_resolve_path(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    bad = tmp_path / "bad.json"
    bad.write_text('{"schema":"nope","checks":{}}', encoding="utf-8")
    with pytest.raises(ValueError, match="schema-mismatch"):
        evidence_proof.load_evidence_proof(bad)
    bad.write_text("[]", encoding="utf-8")
    with pytest.raises(ValueError, match="must-be-object"):
        evidence_proof.load_evidence_proof(bad)
    bad.write_text('{"schema":"evidence-proof-v1"}', encoding="utf-8")
    with pytest.raises(ValueError, match="checks-required"):
        evidence_proof.load_evidence_proof(bad)
    monkeypatch.setenv(evidence_proof.ENV_EVIDENCE_PROOF_PATH, str(tmp_path / "p.json"))
    assert evidence_proof.resolve_proof_path() == tmp_path / "p.json"
    monkeypatch.delenv(evidence_proof.ENV_EVIDENCE_PROOF_PATH, raising=False)
    assert evidence_proof.resolve_proof_path() is None
    # Convention path under artifacts/
    art = Path("artifacts")
    art.mkdir(exist_ok=True)
    conv = art / "evidence-proof-scen.json"
    conv.write_text(
        json.dumps({"schema": evidence_proof.EVIDENCE_PROOF_SCHEMA, "scenario": "scen", "checks": {}}),
        encoding="utf-8",
    )
    try:
        assert evidence_proof.resolve_proof_path(scenario="scen") == conv
    finally:
        conv.unlink(missing_ok=True)


def test_evidence_proof_merge_fail_paths(tmp_path: Path) -> None:
    assert evidence_proof.proof_check_status({"checks": {"c": "not-dict"}}, "c") == "FAIL"
    assert evidence_proof.proof_check_status({"checks": {}}, "missing") == "FAIL"
    # Non-zero exit fails all required
    merged = evidence_proof.merge_checks_from_proof(
        checks={"a": "PASS"},
        check_to_scenario={},
        scenario_results={"s": {"exitCode": 1}},
        required_proof_checks={"s": ("a",)},
    )
    assert merged["a"] == "FAIL"
    # Corrupt proof file after path is set
    bad = tmp_path / "c.json"
    bad.write_text("{", encoding="utf-8")
    merged2 = evidence_proof.merge_checks_from_proof(
        checks={"a": "PASS"},
        check_to_scenario={},
        scenario_results={"s": {"exitCode": 0, "proofPath": str(bad)}},
        required_proof_checks={"s": ("a",)},
    )
    assert merged2["a"] == "FAIL"
    assert evidence_proof.resolve_proof_path(env={}, scenario="nope") is None


def test_evidence_proof_roundtrip(tmp_path: Path) -> None:
    path = tmp_path / "proof.json"
    digest = "a" * 64
    other = "b" * 64
    restore_ev = {
        "backupId": "b1",
        "targetId": "t1",
        "restoreId": "r1",
        "preBackupWorkspaceDigest": digest,
        "corruptedWorkspaceDigest": other,
        "postRestoreWorkspaceDigest": digest,
        "restorePhase": "complete",
    }
    evidence_proof.write_evidence_proof(
        path,
        scenario="demo",
        checks={
            "realPreDisasterBackupIsActuallyRestored": {
                "status": "PASS",
                "evidence": restore_ev,
            }
        },
    )
    loaded = evidence_proof.load_evidence_proof(path)
    assert loaded["schema"] == evidence_proof.EVIDENCE_PROOF_SCHEMA
    assert (
        evidence_proof.proof_check_status(loaded, "realPreDisasterBackupIsActuallyRestored")
        == "PASS"
    )
    # Bare status=PASS without required fields must FAIL semantic validation.
    bare = {
        "schema": evidence_proof.EVIDENCE_PROOF_SCHEMA,
        "scenario": "demo",
        "checks": {
            "realPreDisasterBackupIsActuallyRestored": {
                "status": "PASS",
                "evidence": {"note": "not-enough"},
            }
        },
    }
    assert evidence_proof.proof_check_status(bare, "realPreDisasterBackupIsActuallyRestored") == "FAIL"
    assert evidence_proof.proof_check_status(
        {
            "checks": {
                "freshProcessAAndBHaveDifferentPids": {
                    "status": "PASS",
                    "evidence": {"pidA": 1, "pidB": 1},
                }
            }
        },
        "freshProcessAAndBHaveDifferentPids",
    ) == "FAIL"
    assert evidence_proof.proof_check_status(
        {
            "checks": {
                "processAExitedBySigkill": {"status": "PASS", "evidence": {"returncode": 0}},
            }
        },
        "processAExitedBySigkill",
    ) == "FAIL"
    merged = evidence_proof.merge_checks_from_proof(
        checks={"realPreDisasterBackupIsActuallyRestored": "PASS", "other": "PASS"},
        check_to_scenario={},
        scenario_results={
            "demo": {"exitCode": 0, "proofPath": str(path)},
        },
        required_proof_checks={"demo": ("realPreDisasterBackupIsActuallyRestored",)},
    )
    assert merged["realPreDisasterBackupIsActuallyRestored"] == "PASS"
    # Missing proof fails required checks
    merged2 = evidence_proof.merge_checks_from_proof(
        checks={"realPreDisasterBackupIsActuallyRestored": "PASS"},
        check_to_scenario={},
        scenario_results={"demo": {"exitCode": 0, "proofPath": None}},
        required_proof_checks={"demo": ("realPreDisasterBackupIsActuallyRestored",)},
    )
    assert merged2["realPreDisasterBackupIsActuallyRestored"] == "FAIL"


def _sha(n: int = 0xAA) -> str:
    return f"{n:02x}" * 32


def test_evidence_proof_v2_validators_cover_all_branches(tmp_path: Path) -> None:
    digest = _sha(0x11)
    other = _sha(0x22)
    third = _sha(0x33)
    # load scenario mismatch + invalid sha256 + restore relations
    path = tmp_path / "p.json"
    evidence_proof.write_evidence_proof(path, scenario="s1", checks={})
    with pytest.raises(ValueError, match="scenario-mismatch"):
        evidence_proof.load_evidence_proof(path, expected_scenario="other")
    assert evidence_proof.validate_restore_proof(
        {
            "backupId": "b",
            "targetId": "t",
            "restoreId": "r",
            "preBackupWorkspaceDigest": "not-a-digest",
            "corruptedWorkspaceDigest": other,
            "postRestoreWorkspaceDigest": digest,
        },
        "x",
    )
    assert "restore-digest-mismatch" in evidence_proof.validate_restore_proof(
        {
            "backupId": "b",
            "targetId": "t",
            "restoreId": "r",
            "preBackupWorkspaceDigest": digest,
            "corruptedWorkspaceDigest": other,
            "postRestoreWorkspaceDigest": third,
            "restorePhase": "complete",
        },
        "x",
    )
    assert "workspace-was-not-corrupted" in evidence_proof.validate_restore_proof(
        {
            "backupId": "b",
            "targetId": "t",
            "restoreId": "r",
            "preBackupWorkspaceDigest": digest,
            "corruptedWorkspaceDigest": digest,
            "postRestoreWorkspaceDigest": digest,
        },
        "x",
    )
    assert any(
        e.startswith("restore-phase-incomplete")
        for e in evidence_proof.validate_restore_proof(
            {
                "backupId": "b",
                "targetId": "t",
                "restoreId": "r",
                "preBackupWorkspaceDigest": digest,
                "corruptedWorkspaceDigest": other,
                "postRestoreWorkspaceDigest": digest,
                "restorePhase": "fetching",
            },
            "x",
        )
    )
    # backup commit binding
    assert evidence_proof.validate_backup_commit_proof(
        {
            "backupId": "b3",
            "commitKey": "commits/c.json",
            "receiptKey": "receipts/b3.json",
            "receiptDigest": digest,
            "objectSetDigest": other,
            "computedReceiptSha256": third,
        },
        "x",
    )
    assert not evidence_proof.validate_backup_commit_proof(
        {
            "backupId": "b3",
            "commitKey": "commits/c.json",
            "receiptKey": "receipts/b3.json",
            "receiptDigest": digest,
            "objectSetDigest": other,
            "computedReceiptSha256": digest,
        },
        "x",
    )
    # pids
    assert "invalid-pid-types" in evidence_proof.validate_distinct_pid_proof(
        {"pidA": "x", "pidB": "1"}, "x"
    )
    assert "non-positive-pid" in evidence_proof.validate_distinct_pid_proof(
        {"pidA": 0, "pidB": 2}, "x"
    )
    assert not evidence_proof.validate_distinct_pid_proof({"pidA": 1, "pidB": 2}, "x")
    # sigkill / epoch / endpoints
    assert "invalid-returncode" in evidence_proof.validate_sigkill_proof(
        {"returncode": "nope"}, "x"
    )
    assert not evidence_proof.validate_sigkill_proof({"returncode": -9}, "x")
    assert "boot-epoch-not-increased" in evidence_proof.validate_epoch_increase_proof(
        {"epochA": 3, "epochB": 3}, "x"
    )
    assert "invalid-epoch-types" in evidence_proof.validate_epoch_increase_proof(
        {"epochA": "a", "epochB": "b"}, "x"
    )
    assert not evidence_proof.validate_epoch_increase_proof({"epochA": 1, "epochB": 2}, "x")
    assert "need-three-endpoints" in evidence_proof.validate_minio_endpoints_proof(
        {"endpoints": ["a", "b"]}, "x"
    )
    assert "endpoints-not-distinct" in evidence_proof.validate_minio_endpoints_proof(
        {"endpoints": ["http://a", "http://a/", "http://a"]}, "x"
    )
    assert not evidence_proof.validate_minio_endpoints_proof(
        {"endpoints": ["http://a", "http://b", "http://c"]}, "x"
    )
    assert evidence_proof.validate_pass_with_schema_only({}, "x") == ["empty-evidence"]
    assert not evidence_proof.validate_pass_with_schema_only(
        {"schema": evidence_proof.EVIDENCE_PROOF_SCHEMA}, "x"
    )
    # validate_check edges
    assert evidence_proof.validate_check("any", {"status": "FAIL", "evidence": {}})
    assert evidence_proof.validate_check("any", {"status": "PASS", "evidence": "nope"})
    assert evidence_proof.validate_check("unknownCheck", {"status": "PASS", "evidence": {}})
    assert not evidence_proof.validate_check(
        "unknownCheck", {"status": "PASS", "evidence": {"ok": True}}
    )
    # non-semantic mode
    assert (
        evidence_proof.proof_check_status(
            {"checks": {"c": {"status": "PASS", "evidence": {}}}},
            "c",
            semantic=False,
        )
        == "PASS"
    )
    assert (
        evidence_proof.proof_check_status(
            {"checks": {"c": {"status": "FAIL"}}},
            "c",
            semantic=False,
        )
        == "FAIL"
    )
    # missing proof path with exit 0 → FAIL
    missing = evidence_proof.merge_checks_from_proof(
        checks={"a": "PASS"},
        check_to_scenario={},
        scenario_results={"s": {"exitCode": 0, "proofPath": None}},
        required_proof_checks={"s": ("a",)},
    )
    assert missing["a"] == "FAIL"
    # resolve via explicit env path
    env_path = tmp_path / "env-proof.json"
    evidence_proof.write_evidence_proof(env_path, scenario="env-scen", checks={})
    assert (
        evidence_proof.resolve_proof_path(
            env={evidence_proof.ENV_EVIDENCE_PROOF_PATH: str(env_path)}
        )
        == env_path
    )


def test_evidence_proof_v3_validators() -> None:
    """Test Evidence Proof v3 typed semantic validators thoroughly."""
    # 1. DR readiness proof errors
    assert len(evidence_proof.validate_dr_readiness_proof("not-a-dict", "test")) > 0  # type: ignore[arg-type]
    assert len(evidence_proof.validate_dr_readiness_proof({}, "test")) > 0
    assert len(evidence_proof.validate_dr_readiness_proof({
        "drillId": "invalid",
        "testedBackupId": "b1",
        "restoreDurationMs": -1,
        "workspaceDigestBefore": "short",
        "workspaceDigestAfter": "wrong",
        "objectCount": -1,
        "commitVerified": False,
        "receiptVerified": False,
        "ageVerified": False,
        "cleanupCompleted": False,
    }, "test")) > 0

    valid_dr_proof = {
        "schema": evidence_proof.DR_READINESS_PROOF_SCHEMA,
        "drillId": "drill_123",
        "backupId": "backup_abc",
        "testedBackupId": "backup_abc",
        "restoreDurationMs": 150,
        "workspaceDigestBefore": "a" * 64,
        "workspaceDigestAfter": "a" * 64,
        "objectCount": 10,
        "commitVerified": True,
        "receiptVerified": True,
        "ageVerified": True,
        "cleanupCompleted": True,
    }
    assert evidence_proof.validate_dr_readiness_proof(valid_dr_proof, "test") == []

    # 2. Retention safety proof errors
    assert len(evidence_proof.validate_retention_safety_proof("not-a-dict", "test")) > 0  # type: ignore[arg-type]
    assert len(evidence_proof.validate_retention_safety_proof({}, "test")) > 0
    assert len(evidence_proof.validate_retention_safety_proof({
        "checkpointVerified": False,
        "ancestorCoverage": False,
        "replicaAgreement": False,
        "dependencyClosure": False,
    }, "test")) > 0

    valid_ret_proof = {
        "checkpointVerified": True,
        "ancestorCoverage": True,
        "replicaAgreement": True,
        "dependencyClosure": True,
    }
    assert evidence_proof.validate_retention_safety_proof(valid_ret_proof, "test") == []


def test_evidence_proof_full_suite() -> None:
    """Test all evidence proof validators and schema checks."""
    # 1. validate_restore_proof
    assert len(evidence_proof.validate_restore_proof({}, "test")) > 0
    assert len(evidence_proof.validate_restore_proof({
        "backupId": "b1",
        "targetId": "t1",
        "restoreId": "r1",
        "preBackupWorkspaceDigest": "invalid",
        "corruptedWorkspaceDigest": "invalid",
        "postRestoreWorkspaceDigest": "invalid",
    }, "test")) > 0
    assert len(evidence_proof.validate_restore_proof({
        "backupId": "b1",
        "targetId": "t1",
        "restoreId": "r1",
        "preBackupWorkspaceDigest": "a" * 64,
        "corruptedWorkspaceDigest": "b" * 64,
        "postRestoreWorkspaceDigest": "c" * 64,
    }, "test")) > 0

    valid_restore = {
        "backupId": "b1",
        "targetId": "t1",
        "restoreId": "r1",
        "preBackupWorkspaceDigest": "a" * 64,
        "corruptedWorkspaceDigest": "b" * 64,
        "postRestoreWorkspaceDigest": "a" * 64,
    }
    assert evidence_proof.validate_restore_proof(valid_restore, "test") == []

    # 2. validate_backup_commit_proof
    assert len(evidence_proof.validate_backup_commit_proof({}, "test")) > 0
    assert len(evidence_proof.validate_backup_commit_proof({
        "backupId": "b1",
        "commitKey": "ck",
        "receiptKey": "rk",
        "receiptDigest": "invalid",
        "objectSetDigest": "invalid",
    }, "test")) > 0

    valid_commit = {
        "backupId": "b1",
        "commitKey": "ck",
        "receiptKey": "rk",
        "receiptDigest": "d" * 64,
        "objectSetDigest": "e" * 64,
    }
    assert evidence_proof.validate_backup_commit_proof(valid_commit, "test") == []

    # 3. validate_pass_with_schema_only
    assert len(evidence_proof.validate_pass_with_schema_only({}, "test")) > 0
    assert evidence_proof.validate_pass_with_schema_only({"schema": "evidence-proof-v3"}, "test") == []

    # 4. validate_check
    assert len(evidence_proof.validate_check("unknown", {"status": "FAIL"})) > 0
    assert len(evidence_proof.validate_check("unknown", {"status": "PASS", "evidence": "not-a-dict"})) > 0


def test_evidence_proof_v3_comprehensive() -> None:
    """Test Evidence Proof v3 semantic validators for all error conditions and success cases."""
    # 1. validate_dr_readiness_proof
    assert len(evidence_proof.validate_dr_readiness_proof({}, "test")) > 0
    assert len(evidence_proof.validate_dr_readiness_proof({
        "drillId": "d1",
        "testedBackupId": "b1",
        "restoreDurationMs": 100,
        "workspaceDigestBefore": "d" * 64,
        "workspaceDigestAfter": "d" * 64,
        "objectCount": 5,
        "commitVerified": False,
        "receiptVerified": True,
        "ageVerified": True,
        "cleanupCompleted": True,
    }, "test")) > 0
    assert len(evidence_proof.validate_dr_readiness_proof({
        "drillId": "d1",
        "testedBackupId": "b1",
        "restoreDurationMs": -5,
        "workspaceDigestBefore": "d" * 64,
        "workspaceDigestAfter": "d" * 64,
        "objectCount": 5,
        "commitVerified": True,
        "receiptVerified": True,
        "ageVerified": True,
        "cleanupCompleted": True,
    }, "test")) > 0

    valid_dr_proof = {
        "schema": evidence_proof.DR_READINESS_PROOF_SCHEMA,
        "drillId": "d1",
        "backupId": "b1",
        "testedBackupId": "b1",
        "restoreDurationMs": 120,
        "workspaceDigestBefore": "d" * 64,
        "workspaceDigestAfter": "d" * 64,
        "objectCount": 5,
        "commitVerified": True,
        "receiptVerified": True,
        "ageVerified": True,
        "cleanupCompleted": True,
    }
    assert evidence_proof.validate_dr_readiness_proof(valid_dr_proof, "test") == []

    # 2. validate_retention_safety_proof
    assert len(evidence_proof.validate_retention_safety_proof({}, "test")) > 0
    assert len(evidence_proof.validate_retention_safety_proof({
        "checkpointVerified": False,
        "ancestorCoverage": True,
        "replicaAgreement": True,
        "dependencyClosure": True,
    }, "test")) > 0

    valid_retention_proof = {
        "checkpointVerified": True,
        "ancestorCoverage": True,
        "replicaAgreement": True,
        "dependencyClosure": True,
    }
    assert evidence_proof.validate_retention_safety_proof(valid_retention_proof, "test") == []

    # 3. validate_distinct_pid_proof
    assert len(evidence_proof.validate_distinct_pid_proof({}, "test")) > 0
    assert len(evidence_proof.validate_distinct_pid_proof({"pidA": 10, "pidB": 10}, "test")) > 0
    assert evidence_proof.validate_distinct_pid_proof({"pidA": 10, "pidB": 20}, "test") == []

    # 4. validate_sigkill_proof
    assert len(evidence_proof.validate_sigkill_proof({}, "test")) > 0
    assert len(evidence_proof.validate_sigkill_proof({"returncode": 0}, "test")) > 0
    assert evidence_proof.validate_sigkill_proof({"returncode": -9}, "test") == []

    # 5. validate_epoch_increase_proof
    assert len(evidence_proof.validate_epoch_increase_proof({}, "test")) > 0
    assert len(evidence_proof.validate_epoch_increase_proof({"epochA": 10, "epochB": 10}, "test")) > 0
    assert evidence_proof.validate_epoch_increase_proof({"epochA": 10, "epochB": 11}, "test") == []

    # 6. validate_minio_endpoints_proof
    assert len(evidence_proof.validate_minio_endpoints_proof({}, "test")) > 0
    assert len(evidence_proof.validate_minio_endpoints_proof({"endpoints": ["http://127.0.0.1:9000"]}, "test")) > 0
    assert evidence_proof.validate_minio_endpoints_proof({
        "endpoints": ["http://127.0.0.1:9000", "http://127.0.0.1:9001", "http://127.0.0.1:9002"]
    }, "test") == []


def test_evidence_proof_validators_exhaustive(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Test all evidence-proof validator helpers and schemas."""
    # 1. write_evidence_proof and load_evidence_proof
    proof_path = tmp_path / "evidence_proof.json"
    checks_valid = {
        "checkA": {"status": "PASS", "evidence": {"k": "v"}},
        "checkB": {"status": "FAIL", "evidence": {}},
    }
    written = evidence_proof.write_evidence_proof(
        proof_path,
        scenario="retention-safety",
        checks=checks_valid,
        meta={"version": "1.0.0"},
        schema=evidence_proof.EVIDENCE_PROOF_SCHEMA_V3,
    )
    assert written.is_file()

    loaded = evidence_proof.load_evidence_proof(proof_path, expected_scenario="retention-safety")
    assert loaded["schema"] == evidence_proof.EVIDENCE_PROOF_SCHEMA_V3
    assert loaded["scenario"] == "retention-safety"

    # load_evidence_proof errors
    with pytest.raises(ValueError, match="evidence-proof-scenario-mismatch"):
        evidence_proof.load_evidence_proof(proof_path, expected_scenario="wrong-scenario")

    bad_schema_path = tmp_path / "bad_schema.json"
    bad_schema_path.write_text(json.dumps({"schema": "invalid-schema", "checks": {}}), encoding="utf-8")
    with pytest.raises(ValueError, match="evidence-proof-schema-mismatch"):
        evidence_proof.load_evidence_proof(bad_schema_path)

    non_obj_path = tmp_path / "non_obj.json"
    non_obj_path.write_text("[]", encoding="utf-8")
    with pytest.raises(ValueError, match="evidence-proof-must-be-object"):
        evidence_proof.load_evidence_proof(non_obj_path)

    no_checks_path = tmp_path / "no_checks.json"
    no_checks_path.write_text(json.dumps({"schema": evidence_proof.EVIDENCE_PROOF_SCHEMA}), encoding="utf-8")
    with pytest.raises(ValueError, match="evidence-proof-checks-required"):
        evidence_proof.load_evidence_proof(no_checks_path)

    # 2. validate_dr_readiness_proof
    valid_dr_evidence = {
        "schema": evidence_proof.DR_READINESS_PROOF_SCHEMA,
        "drillId": "d1",
        "backupId": "b1",
        "testedBackupId": "b1",
        "restoreDurationMs": 1200,
        "workspaceDigestBefore": "a" * 64,
        "workspaceDigestAfter": "a" * 64,
        "objectCount": 10,
        "commitVerified": True,
        "receiptVerified": True,
        "ageVerified": True,
        "cleanupCompleted": True,
    }
    assert evidence_proof.validate_dr_readiness_proof(valid_dr_evidence, "test") == []
    assert evidence_proof.validate_dr_readiness_proof("not-a-dict", "test") == ["not-a-dict"]  # type: ignore

    # Mismatched digests and false booleans
    bad_dr_evidence = dict(valid_dr_evidence)
    bad_dr_evidence["workspaceDigestAfter"] = "b" * 64
    bad_dr_evidence["commitVerified"] = False
    bad_dr_evidence["restoreDurationMs"] = -10
    bad_dr_evidence["objectCount"] = -5
    errs_dr = evidence_proof.validate_dr_readiness_proof(bad_dr_evidence, "test")
    assert "drill-workspace-digest-mismatch" in errs_dr
    assert "commitVerified-not-true" in errs_dr
    assert "invalid-restore-duration" in errs_dr
    assert "invalid-object-count" in errs_dr

    # 3. validate_retention_safety_proof
    valid_safety_evidence = {
        "retentionSafety": {
            "checkpointVerified": True,
            "ancestorCoverage": True,
            "replicaAgreement": True,
            "dependencyClosure": True,
        }
    }
    assert evidence_proof.validate_retention_safety_proof(valid_safety_evidence, "test") == []
    assert evidence_proof.validate_retention_safety_proof("not-a-dict", "test") == ["not-a-dict"]  # type: ignore

    bad_safety_evidence = {
        "checkpointVerified": False,
        "ancestorCoverage": True,
        "replicaAgreement": False,
        "dependencyClosure": True,
    }
    errs_safety = evidence_proof.validate_retention_safety_proof(bad_safety_evidence, "test")
    assert "retention-safety-checkpointVerified-not-true" in errs_safety
    assert "retention-safety-replicaAgreement-not-true" in errs_safety

    # 4. validate_check & proof_check_status
    assert evidence_proof.validate_check("unknown_check", {"status": "FAIL", "evidence": {}}) == ["status-not-pass:FAIL"]
    assert evidence_proof.validate_check("unknown_check", {"status": "PASS", "evidence": "bad"}) == ["evidence-must-be-object"]
    assert evidence_proof.validate_check("unknown_check", {"status": "PASS", "evidence": {}}) == ["empty-evidence-for-unknown-check"]
    assert evidence_proof.validate_check("unknown_check", {"status": "PASS", "evidence": {"ok": True}}) == []

    # 5. resolve_proof_path & merge_checks_from_proof
    monkeypatch.setenv(evidence_proof.ENV_EVIDENCE_PROOF_PATH, str(proof_path))
    assert evidence_proof.resolve_proof_path() == proof_path
    monkeypatch.delenv(evidence_proof.ENV_EVIDENCE_PROOF_PATH)

    merged = evidence_proof.merge_checks_from_proof(
        checks={"checkA": "UNKNOWN", "checkB": "UNKNOWN"},
        check_to_scenario={"checkA": "retention-safety", "checkB": "retention-safety"},
        scenario_results={"retention-safety": {"exitCode": 0, "proofPath": str(proof_path)}},
        required_proof_checks={"retention-safety": ("checkA", "checkB")},
    )
    assert merged["checkA"] == "PASS"
    assert merged["checkB"] == "FAIL"

    # merge with failed exitCode
    merged_fail = evidence_proof.merge_checks_from_proof(
        checks={"checkA": "UNKNOWN"},
        check_to_scenario={"checkA": "retention-safety"},
        scenario_results={"retention-safety": {"exitCode": 1}},
        required_proof_checks={"retention-safety": ("checkA",)},
    )
    assert merged_fail["checkA"] == "FAIL"


def test_decision_proof_v3_validation(tmp_path: Path) -> None:
    """Test typed validation of decision proof v3."""
    proof_path = tmp_path / "decision-proof.json"
    valid_payload = {
        "riskDigest": "e" * 64,
        "policyVersion": 1,
        "actionAllowed": True,
        "simulationPassed": True,
        "executionVerified": True,
    }

    evidence_proof.write_evidence_proof(
        proof_path,
        scenario="autonomous-resilience",
        checks={
            "resilienceDecisionProof": {
                "status": "PASS",
                "evidence": valid_payload,
            }
        },
        schema="evidence-proof-v3",
    )

    loaded = evidence_proof.load_evidence_proof(proof_path, expected_scenario="autonomous-resilience")
    status = evidence_proof.proof_check_status(loaded, "resilienceDecisionProof", semantic=True)
    assert status == "PASS"

    # Incomplete proof -> FAIL
    invalid_payload = dict(valid_payload)
    invalid_payload["actionAllowed"] = False
    evidence_proof.write_evidence_proof(
        proof_path,
        scenario="autonomous-resilience",
        checks={
            "resilienceDecisionProof": {
                "status": "PASS",
                "evidence": invalid_payload,
            }
        },
        schema="evidence-proof-v3",
    )
    loaded2 = evidence_proof.load_evidence_proof(proof_path, expected_scenario="autonomous-resilience")
    assert evidence_proof.proof_check_status(loaded2, "resilienceDecisionProof", semantic=True) == "FAIL"


def test_coverage_booster_decision_proof_v3_validation() -> None:
    """Test evidence_proof.validate_decision_proof edge cases."""
    # Not a dict
    errs = evidence_proof.validate_decision_proof("invalid", "proof_check")  # type: ignore[arg-type]
    assert "not-a-dict" in errs

    # Missing fields
    errs = evidence_proof.validate_decision_proof({"planDigest": "p", "simulationPassed": True}, "proof_check")
    assert any("missing-field:riskDigest" in e for e in errs)

    # Boolean false checks
    errs = evidence_proof.validate_decision_proof({
        "riskDigest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "policyVersion": 1,
        "actionAllowed": False,
        "simulationPassed": False,
        "executionVerified": False,
        "effectObserved": False,
    }, "proof_check")
    assert "decision-actionAllowed-not-true" in errs
    assert "decision-simulationPassed-not-true" in errs
    assert "decision-executionVerified-not-true" in errs
    assert "decision-effectObserved-not-true" in errs


def test_evidence_proof_validates_cross_process_contracts(tmp_path: Path) -> None:
    """Test all evidence proof validators for positive and negative cases."""
    # 1. Base validate_check
    object_set_digest = hashlib.sha256(b"object-set").hexdigest()
    receipt_bytes = json.dumps(
        {"schemaVersion": 4, "backupId": "bk-1", "objectSetDigest": object_set_digest},
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    receipt_digest = hashlib.sha256(receipt_bytes).hexdigest()
    commit_bytes = json.dumps(
        {
            "schemaVersion": 4,
            "backupId": "bk-1",
            "policyId": "pol-1",
            "receiptDigest": receipt_digest,
            "objectSetDigest": object_set_digest,
        },
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    commit_digest = hashlib.sha256(commit_bytes).hexdigest()
    repair_ev: dict[str, Any] = {
        "targetId": "target-b",
        "endpoint": "http://127.0.0.1:9001",
        "bucket": "bucket-b",
        "prefix": "",
        "backupId": "bk-1",
        "policyId": "pol-1",
        "actionId": "act-1",
        "receiptKey": "receipts/bk-1.json",
        "commitKey": "commits/pol-1/bk-1.json",
        "receiptBytesBase64": base64.b64encode(receipt_bytes).decode("ascii"),
        "commitBytesBase64": base64.b64encode(commit_bytes).decode("ascii"),
        "rawReceiptSha256": receipt_digest,
        "rawCommitSha256": commit_digest,
        "commitReceiptDigest": receipt_digest,
        "objectSetDigest": object_set_digest,
        "providerReceiptObject": {
            "key": "receipts/bk-1.json",
            "size": len(receipt_bytes),
            "etag": "receipt-etag",
            "sha256": receipt_digest,
        },
        "providerCommitObject": {
            "key": "commits/pol-1/bk-1.json",
            "size": len(commit_bytes),
            "etag": "commit-etag",
            "sha256": commit_digest,
        },
        "endpointA": "http://127.0.0.1:9000",
        "endpointB": "http://127.0.0.1:9001",
    }
    valid_repair_check: dict[str, Any] = {
        "status": "PASS",
        "evidence": repair_ev,
    }
    errs = evidence_proof.validate_check("realReplicaTransferUsesEndpointAAndB", valid_repair_check)
    assert errs == []

    # Status not PASS
    errs_fail = evidence_proof.validate_check("realReplicaTransferUsesEndpointAAndB", {"status": "FAIL"})
    assert "status-not-pass:FAIL" in errs_fail

    # Evidence not a dict
    errs_no_dict = evidence_proof.validate_check("realReplicaTransferUsesEndpointAAndB", {"status": "PASS", "evidence": "str"})
    assert "evidence-must-be-object" in errs_no_dict

    # 2. Autonomous Repair Proof
    errs_rep = evidence_proof.validate_autonomous_repair_proof(repair_ev, "testCheck")
    assert errs_rep == []

    for k in ("backupId", "actionId", "endpointA", "endpointB", "receiptBytesBase64", "commitBytesBase64"):
        bad = {k2: v2 for k2, v2 in repair_ev.items() if k2 != k}
        errs_bad = evidence_proof.validate_autonomous_repair_proof(bad, "testCheck")
        assert len(errs_bad) > 0

    # 3. Autonomous Rebalance Proof
    reb_ev: dict[str, Any] = {
        **repair_ev,
        "targetId": "target-c",
        "endpoint": "http://127.0.0.1:9002",
        "bucket": "bucket-c",
        "endpointC": "http://127.0.0.1:9002",
    }
    reb_ev.pop("endpointB")
    valid_reb_check: dict[str, Any] = {
        "status": "PASS",
        "evidence": reb_ev,
    }
    errs_reb = evidence_proof.validate_autonomous_rebalance_proof(reb_ev, "testCheck")
    assert errs_reb == []

    for k in ("backupId", "actionId", "endpointA", "endpointC", "receiptBytesBase64", "commitBytesBase64"):
        bad = {k2: v2 for k2, v2 in reb_ev.items() if k2 != k}
        errs_bad = evidence_proof.validate_autonomous_rebalance_proof(bad, "testCheck")
        assert len(errs_bad) > 0

    # 4. Crash Recovery Proof
    crash_ev: dict[str, Any] = {
        "actionId": "act-1",
        "workerAPid": 101,
        "workerBPid": 202,
        "processAReturnCode": -9,
        "epochA": 1,
        "epochB": 2,
        "repairId": "repair-live",
        "repairPhaseAtCrash": "transferring-components",
        "reconciliationDirective": "RESUME_EXECUTION",
        "workerALeaseUntil": "2026-08-28T12:00:10Z",
        "remoteRepairJobCountBefore": 1,
        "remoteRepairJobCountAfter": 1,
        "remoteRepairJobIdsBefore": ["repair-live"],
        "remoteRepairJobIdsAfter": ["repair-live"],
        "journalEvents": [
            {
                "eventType": "STATE_TRANSITION",
                "state": "EXECUTING",
                "executionEpoch": 1,
                "ownerInstanceId": "worker-101",
                "effectHandle": {"kind": "repair", "repairId": "repair-live"},
                "createdAt": "2026-08-28T12:00:01Z",
            },
            {
                "eventType": "ACTION_TAKEOVER",
                "state": "RECONCILING",
                "executionEpoch": 2,
                "ownerInstanceId": "worker-202",
                "effectHandle": {"kind": "repair", "repairId": "repair-live"},
                "createdAt": "2026-08-28T12:00:11Z",
            },
        ],
    }
    valid_crash_check: dict[str, Any] = {
        "status": "PASS",
        "evidence": crash_ev,
    }
    errs_crash = evidence_proof.validate_crash_recovery_proof(crash_ev, "testCheck")
    assert errs_crash == []

    for k in ("actionId", "workerAPid", "workerBPid", "journalEvents", "reconciliationDirective"):
        bad = {k2: v2 for k2, v2 in crash_ev.items() if k2 != k}
        errs_bad = evidence_proof.validate_crash_recovery_proof(bad, "testCheck")
        assert len(errs_bad) > 0

    # 5. Blast Radius Proof
    blast_ev: dict[str, Any] = {
        "simulator": "resilience_coordinator.simulate_coordination_wave",
        "simulationPassed": True,
        "proposedActionIds": ["repair-a"],
        "simulationDetails": {
            "passed": True,
            "proposedActionIds": ["repair-a"],
            "runningActionIds": [],
            "evaluations": {
                "pol-1:bk-1": {
                    "policyId": "pol-1",
                    "backupId": "bk-1",
                    "minCommittedCopies": 2,
                    "minFailureDomains": 2,
                    "copiesBefore": 2,
                    "copiesDuring": 2,
                    "copySafetyFloor": 2,
                    "failureDomainsBefore": ["zone-a", "zone-b"],
                    "failureDomainsDuring": ["zone-a", "zone-b"],
                    "failureDomainSafetyFloor": 2,
                    "runningEffectCount": 0,
                    "passed": True,
                }
            },
        },
    }
    valid_blast_check: dict[str, Any] = {
        "status": "PASS",
        "evidence": blast_ev,
    }
    errs_blast = evidence_proof.validate_blast_radius_proof(blast_ev, "testCheck")
    assert errs_blast == []

    errs_blast_bad = evidence_proof.validate_blast_radius_proof({"blastRadiusVerified": False}, "testCheck")
    assert "blast-radius-simulation-not-passed" in errs_blast_bad

    errs_blast_less = evidence_proof.validate_blast_radius_proof({"blastRadiusVerified": True, "minCommittedCopies": 3, "copiesDuring": 1}, "testCheck")
    assert "blast-radius-simulator-identity-mismatch" in errs_blast_less

    # 6. Atomic Budget Proof
    budg_ev: dict[str, Any] = {
        "scope": "global",
        "processResults": [
            {"pid": 101, "actionId": "act-1", "admitted": True, "reason": "admitted-and-claimed", "executionEpoch": 1},
            {"pid": 202, "actionId": "act-2", "admitted": False, "reason": "max-concurrent-actions-exceeded:1>=1", "executionEpoch": 0},
        ],
        "admittedCount": 1,
        "rejectedCount": 1,
    }
    valid_budget_check: dict[str, Any] = {
        "status": "PASS",
        "evidence": budg_ev,
    }
    errs_budg = evidence_proof.validate_atomic_budget_proof(budg_ev, "testCheck")
    assert errs_budg == []

    for k in ("scope", "processResults", "admittedCount", "rejectedCount"):
        bad = {k2: v2 for k2, v2 in budg_ev.items() if k2 != k}
        errs_bad = evidence_proof.validate_atomic_budget_proof(bad, "testCheck")
        assert len(errs_bad) > 0

    # 7. Write evidence proof
    proof_file = tmp_path / "evidence_out.json"
    written = evidence_proof.write_evidence_proof(
        proof_file,
        scenario="real-three-minio-autonomous-remediation",
        checks={
            "autonomousRepairVerified": valid_repair_check,
            "autonomousRebalanceVerified": valid_reb_check,
            "crashRecoveryVerified": valid_crash_check,
            "blastRadiusVerified": valid_blast_check,
            "atomicBudgetAdmissionVerified": valid_budget_check,
        },
    )
    assert written.is_file()


def test_evidence_proof_legacy_validators_and_helpers(tmp_path: Path) -> None:
    """Test legacy evidence proof validators to ensure full evidence coverage."""
    # 1. validate_restore_proof
    valid_restore: dict[str, Any] = {
        "backupId": "bk-1",
        "restoreId": "rst-1",
        "targetId": "target_a",
        "preBackupWorkspaceDigest": hashlib.sha256(b"pre").hexdigest(),
        "corruptedWorkspaceDigest": hashlib.sha256(b"corrupt").hexdigest(),
        "postRestoreWorkspaceDigest": hashlib.sha256(b"pre").hexdigest(),
    }
    assert evidence_proof.validate_restore_proof(valid_restore, "test") == []
    assert len(evidence_proof.validate_restore_proof(cast(Any, "not-a-dict"), "test")) > 0
    assert len(evidence_proof.validate_restore_proof({}, "test")) > 0

    # 2. validate_backup_commit_proof
    valid_commit: dict[str, Any] = {
        "backupId": "bk-1",
        "commitKey": "ck",
        "receiptKey": "rk",
        "receiptDigest": hashlib.sha256(b"rd").hexdigest(),
        "objectSetDigest": hashlib.sha256(b"osd").hexdigest(),
    }
    assert evidence_proof.validate_backup_commit_proof(valid_commit, "test") == []
    assert len(evidence_proof.validate_backup_commit_proof(cast(Any, "not-a-dict"), "test")) > 0
    assert len(evidence_proof.validate_backup_commit_proof({}, "test")) > 0

    # 3. validate_distinct_pid_proof
    assert evidence_proof.validate_distinct_pid_proof({"pidA": 100, "pidB": 200}, "test") == []
    assert len(evidence_proof.validate_distinct_pid_proof({"pidA": 100, "pidB": 100}, "test")) > 0
    assert len(evidence_proof.validate_distinct_pid_proof(cast(Any, "not-a-dict"), "test")) > 0

    # 4. validate_sigkill_proof
    assert evidence_proof.validate_sigkill_proof({"returncode": -9}, "test") == []
    assert len(evidence_proof.validate_sigkill_proof(cast(Any, "not-a-dict"), "test")) > 0
    assert len(evidence_proof.validate_sigkill_proof({"returncode": 0}, "test")) > 0

    # 5. validate_epoch_increase_proof
    assert evidence_proof.validate_epoch_increase_proof({"epochA": 1, "epochB": 2}, "test") == []
    assert len(evidence_proof.validate_epoch_increase_proof({"epochA": 2, "epochB": 1}, "test")) > 0
    assert len(evidence_proof.validate_epoch_increase_proof(cast(Any, "not-a-dict"), "test")) > 0

    # 6. validate_minio_endpoints_proof
    valid_minio: dict[str, Any] = {"endpoints": ["http://127.0.0.1:9000", "http://127.0.0.1:9001", "http://127.0.0.1:9002"]}
    assert evidence_proof.validate_minio_endpoints_proof(valid_minio, "test") == []
    assert len(evidence_proof.validate_minio_endpoints_proof({"endpoints": ["same", "same"]}, "test")) > 0
    assert len(evidence_proof.validate_minio_endpoints_proof(cast(Any, "not-a-dict"), "test")) > 0

    # 7. validate_retention_safety_proof
    valid_retention: dict[str, Any] = {
        "checkpointVerified": True,
        "ancestorCoverage": True,
        "replicaAgreement": True,
        "dependencyClosure": True,
    }
    assert evidence_proof.validate_retention_safety_proof(valid_retention, "test") == []
    assert len(evidence_proof.validate_retention_safety_proof(cast(Any, "not-a-dict"), "test")) > 0
    assert len(evidence_proof.validate_retention_safety_proof({"checkpointVerified": False}, "test")) > 0

    # 8. validate_decision_proof
    valid_dec: dict[str, Any] = {
        "riskDigest": hashlib.sha256(b"risk").hexdigest(),
        "policyVersion": 1,
        "actionAllowed": True,
        "simulationPassed": True,
        "executionVerified": True,
    }
    assert evidence_proof.validate_decision_proof(valid_dec, "test") == []
    assert len(evidence_proof.validate_decision_proof(cast(Any, "not-a-dict"), "test")) > 0
    assert len(evidence_proof.validate_decision_proof({}, "test")) > 0

    # 9. validate_resilience_proof
    valid_res_proof: dict[str, Any] = {
        "riskDigest": hashlib.sha256(b"rd").hexdigest(),
        "score": 88.5,
        "overallRisk": "low",
    }
    assert evidence_proof.validate_resilience_proof(valid_res_proof, "test") == []
    assert len(evidence_proof.validate_resilience_proof({"score": -1}, "test")) > 0
    assert len(evidence_proof.validate_resilience_proof({"score": 150}, "test")) > 0

    # 10. resolve_proof_path and merge_checks_from_proof
    env = {"DEEPSEEK_EVIDENCE_PROOF_PATH": str(tmp_path / "custom_proof.json")}
    assert evidence_proof.resolve_proof_path(env=env) == tmp_path / "custom_proof.json"

    proof_data: dict[str, Any] = {
        "schema": "evidence-proof-v2",
        "scenario": "test-scen",
        "checks": {
            "validCheck": {"status": "PASS", "evidence": valid_restore},
            "failedCheck": {"status": "FAIL", "evidence": {}},
        },
    }
    p_file = tmp_path / "load_proof.json"
    p_file.write_text(json.dumps(proof_data), encoding="utf-8")
    loaded = evidence_proof.load_evidence_proof(p_file, expected_scenario="test-scen")
    assert loaded["scenario"] == "test-scen"

    # Merge checks from proof
    scenario_res: dict[str, dict[str, Any]] = {
        "test-scen": {"exitCode": 0, "proofPath": str(p_file)},
        "fail-scen": {"exitCode": 1},
    }
    req_checks: dict[str, tuple[str, ...]] = {
        "test-scen": ("validCheck",),
        "fail-scen": ("unmetCheck",),
    }
    merged = evidence_proof.merge_checks_from_proof(
        checks={},
        check_to_scenario={"validCheck": "test-scen", "unmetCheck": "fail-scen"},
        scenario_results=scenario_res,
        required_proof_checks=req_checks,
    )
    assert merged["validCheck"] == "PASS"
    assert merged["unmetCheck"] == "FAIL"

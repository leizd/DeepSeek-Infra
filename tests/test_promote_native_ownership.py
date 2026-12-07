"""Tests for `scripts/promote_native_ownership.py`."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from deepseek_infra.infra.native_runtime import authority
from scripts import assemble_native_5_0_evidence as assembler
from scripts import native_runtime_evidence as validator
from scripts import promote_native_ownership as promoter

ROOT = Path(__file__).resolve().parents[1]


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8", newline="\n")
    return path


def _make_evidence_suite(tmp_path: Path, *, head: str) -> dict[str, Path]:
    ev = tmp_path / "artifacts" / "ev"
    control = _write_json(
        ev / "control-domain-cutover.json",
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
    rust = _write_json(
        ev / "rust-store-cutover.json",
        {
            "schema": "native-rust-store-cutover-v1",
            "ok": True,
            "status": "PASS",
            "sourceContext": {"testedRevision": head, "sourceTreeDirty": False},
            "mechanicalDenialsVerified": len(authority.RUST_DATA_DOMAINS),
            "domains": {d: {"ok": True} for d in authority.RUST_DATA_DOMAINS},
        },
    )
    provider = _write_json(
        ev / "native-provider-recovery.json",
        {
            "schema": "native-s3-provider-recovery-e2e-v1",
            "ok": True,
            "status": "PASS",
            "testedRevision": head,
            "sourceTreeDirty": False,
            "steps": [{"name": step, "exitCode": 0} for step in assembler.REQUIRED_PROVIDER_STEPS],
        },
    )
    all_counters = {
        "static_ui": 5,
        "gateway_config": 5,
        "go_control_status": 5,
        "cutover_status": 5,
        "gateway_skills": 5,
        "scheduler_status": 5,
        "federation_readiness": 5,
        "mcp_jsonrpc": 5,
        "a2a_protocol": 5,
        "chat_models_validation": 5,
        "streaming_chat_tool_loop": 5,
        "agent_run_lifecycle": 5,
        "rag_reindex_and_citation": 5,
        "automation_lifecycle": 5,
        "backup_dr_drill": 5,
        "media_lifecycle": 5,
        "file_upload_and_reader": 5,
        "browser_safety_refusal": 5,
        "ssrf_policy_refusal": 5,
        "observability_and_subsystem_reads": 5,
    }
    zero = _write_json(
        ev / "full-stack-zero-invariants.json",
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
                    "evidence": {"pythonProcessesObserved": [], "succeeded": all_counters},
                }
                for inv in validator.REQUIRED_ZERO_INVARIANTS
            },
        },
    )
    return {"control": control, "rust": rust, "provider": provider, "zero": zero}


def test_every_production_domain_in_real_ownership_matrix_has_declared_proof_rule() -> None:
    matrix = json.loads((ROOT / "release" / "native_runtime_ownership_v1.json").read_text(encoding="utf-8"))
    production_ids = {
        str(d["id"])
        for d in matrix["domains"]
        if not (d.get("production") is False and d.get("target_owner") == "python")
    }
    assert production_ids == set(promoter.DOMAIN_PROOF_RULES)
    assert len(production_ids) == 82  # 21 control + 52 data + 8 security + 1 client


def test_promote_all_production_domains_when_all_exact_head_proofs_pass(tmp_path: Path) -> None:
    head = "a" * 40
    ownership_copy = tmp_path / "release" / "native_runtime_ownership_v1.json"
    ownership_copy.parent.mkdir(parents=True, exist_ok=True)
    ownership_copy.write_text(
        (ROOT / "release" / "native_runtime_ownership_v1.json").read_text(encoding="utf-8"),
        encoding="utf-8",
        newline="\n",
    )
    suite = _make_evidence_suite(tmp_path, head=head)

    summary = promoter.evaluate_ownership_promotion(
        root=tmp_path,
        exact_head=head,
        ownership_path=ownership_copy,
        control_cutover_path=suite["control"],
        rust_cutover_path=suite["rust"],
        provider_recovery_path=suite["provider"],
        zero_invariants_path=suite["zero"],
        apply=True,
    )
    assert summary["allProductionNative"] is True
    assert summary["blockedCount"] == 0
    assert summary["promotedCount"] == 64
    assert summary["referencePreserved"] == ["migration_release_tooling", "offline_eval_oracle"]

    updated = json.loads(ownership_copy.read_text(encoding="utf-8"))
    for d in updated["domains"]:
        if d.get("production") is False and d.get("target_owner") == "python":
            assert d["current_owner"] == "python"
        else:
            assert d["current_owner"] == d["target_owner"]
            assert d["current_owner"] != "python"


def test_promote_fails_closed_when_provider_missing_or_control_stale(tmp_path: Path) -> None:
    head = "b" * 40
    ownership_copy = tmp_path / "release" / "native_runtime_ownership_v1.json"
    ownership_copy.parent.mkdir(parents=True, exist_ok=True)
    ownership_copy.write_text(
        (ROOT / "release" / "native_runtime_ownership_v1.json").read_text(encoding="utf-8"),
        encoding="utf-8",
        newline="\n",
    )
    suite = _make_evidence_suite(tmp_path, head=head)

    stale_control = json.loads(suite["control"].read_text(encoding="utf-8"))
    stale_control["sourceContext"]["testedRevision"] = "c" * 40
    _write_json(suite["control"], stale_control)

    summary = promoter.evaluate_ownership_promotion(
        root=tmp_path,
        exact_head=head,
        ownership_path=ownership_copy,
        control_cutover_path=suite["control"],
        rust_cutover_path=suite["rust"],
        provider_recovery_path=None,
        zero_invariants_path=suite["zero"],
        apply=False,
    )
    assert summary["allProductionNative"] is False
    assert "federation_private_key_custody" in summary["blocked"]
    assert "ed25519_sign_verify" in summary["blocked"]
    assert "backup_scheduler" in summary["blocked"]
    assert "s3_minio_streaming" in summary["blocked"]
    assert any(b["code"] == "REVISION_MISMATCH_CONTROL_CUTOVER" for b in summary["artifactBlockers"])

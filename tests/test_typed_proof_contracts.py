"""Typed proof contracts (diagnostics) against the frozen compat vectors.

The Python engine that produced the five typed proof payloads was retired in Wave 2
(archive tag ``archive/python-oracle-<VERSION>``). Python still gates release evidence,
so ``deepseek_infra.infra.diagnostics.typed_proof_contracts`` keeps the schema, shape
and canonical ``proofDigest`` binding of every typed proof; Ed25519 signature
verification is owned by the Rust ``deepseek-proof`` / ``deepseek-federation`` crates,
which replay the same vectors. This module pins the Python side to those vectors.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
from collections.abc import Callable

import pytest

from deepseek_infra.infra.diagnostics import evidence_proof as ep
from deepseek_infra.infra.diagnostics import typed_proof_contracts as tp

ROOT = Path(__file__).resolve().parents[1]

VECTORS: tuple[tuple[str, str, tuple[str, ...], Callable[..., list[str]]], ...] = (
    (
        "v12",
        "federation_trust_proof_vector.json",
        tp.FEDERATION_TRUST_PROOF_CHECKS,
        ep.validate_typed_federation_trust_proof,
    ),
    (
        "v10",
        "federated_replica_proof_vector.json",
        tp.FEDERATED_REPLICA_PROOF_CHECKS,
        ep.validate_typed_federated_replica_proof,
    ),
    ("v11", "federated_dr_proof_vector.json", tp.FEDERATED_DR_PROOF_CHECKS, ep.validate_typed_federated_dr_proof),
    (
        "v5",
        "federation_runtime_proof_vector.json",
        tp.FEDERATION_RUNTIME_PROOF_CHECKS,
        ep.validate_typed_federation_runtime_proof,
    ),
    (
        "v8",
        "predictive_planning_proof_vector.json",
        tp.PREDICTIVE_PLANNING_PROOF_CHECKS,
        ep.validate_typed_predictive_planning_proof,
    ),
)


def _proof(version: str, name: str) -> dict:
    path = ROOT / "compat" / "native-runtime" / version / "evidence" / name
    return json.loads(path.read_text(encoding="utf-8"))["valid_proof"]


@pytest.mark.parametrize(("version", "name", "checks", "validator"), VECTORS, ids=[v[0] for v in VECTORS])
def test_frozen_valid_proof_passes_every_check_and_tampering_fails_closed(
    version: str, name: str, checks: tuple[str, ...], validator: Callable[..., list[str]]
) -> None:
    proof = _proof(version, name)
    for check_name in checks:
        assert validator(proof, check_name) == [], check_name
        assert ep.validate_check(check_name, {"status": "PASS", "evidence": proof}) == [], check_name
    tampered = copy.deepcopy(proof)
    tampered["validatedAt"] = "2099-01-01T00:00:00Z"
    assert "proof-digest-mismatch" in validator(tampered, checks[0])
    assert validator([], checks[0]) == ["proof-must-be-object"]
    assert validator({}, checks[0])
    unsupported = validator(proof, "notARealCheck")
    assert unsupported and unsupported[0].startswith("unsupported-")


def test_contract_check_names_equal_the_frozen_vector_check_names() -> None:
    for version, name, checks, _ in VECTORS:
        path = ROOT / "compat" / "native-runtime" / version / "evidence" / name
        frozen = json.loads(path.read_text(encoding="utf-8"))
        if "check_names" in frozen:
            assert tuple(frozen["check_names"]) == checks, version


def _apply(candidate: dict, op: dict) -> None:
    """Apply one frozen mutation (JSON-patch style, nested pointer, add/replace/remove)."""
    for operation in op.get("operations", [op]):
        parts = str(operation["pointer"]).lstrip("/").split("/")
        target: object = candidate
        for part in parts[:-1]:
            target = target[int(part)] if isinstance(target, list) else target[part]  # type: ignore[index]
        leaf: int | str = int(parts[-1]) if isinstance(target, list) else parts[-1]
        if operation["op"] == "remove":
            if isinstance(target, list):
                target.pop(leaf)  # type: ignore[arg-type]
            elif isinstance(target, dict):
                target.pop(leaf)
        elif operation["op"] in {"add", "replace"}:
            value = copy.deepcopy(operation.get("value"))
            if isinstance(target, list):
                target[leaf] = value  # type: ignore[index]
            elif isinstance(target, dict):
                target[leaf] = value


def test_frozen_vector_mutations_cannot_forge_a_digest_bound_proof() -> None:
    for version, name, checks, validator in VECTORS:
        frozen = json.loads((ROOT / "compat" / "native-runtime" / version / "evidence" / name).read_text(encoding="utf-8"))
        for invalid in frozen.get("invalid_cases", []):
            candidate = copy.deepcopy(frozen["valid_proof"])
            _apply(candidate, {"op": "replace", "pointer": invalid["path"], "value": invalid["replacement"]})
            assert "proof-digest-mismatch" in validator(candidate, checks[0]), (version, invalid.get("name"))


def test_recomputed_proof_digest_still_requires_valid_federation_semantics() -> None:
    version, name, checks, validator = VECTORS[0]
    frozen = json.loads((ROOT / "compat" / "native-runtime" / version / "evidence" / name).read_text(encoding="utf-8"))
    candidate = copy.deepcopy(frozen["valid_proof"])
    invalid = next(case for case in frozen["mutation_cases"] if case["name"] == "source-peer-root-key")
    _apply(candidate, invalid)
    candidate["proofDigest"] = tp._typed_digest(candidate)
    errors = validator(candidate, checks[0])
    assert errors
    assert "proof-digest-mismatch" not in errors
    assert "archived-proof-validation-unavailable" not in errors


def test_canonical_json_is_sort_keyed_compact_utf8_and_rejects_non_finite() -> None:
    assert tp.canonical_json_bytes({"b": 1, "a": [True, None, "é"]}) == '{"a":[true,null,"é"],"b":1}'.encode("utf-8")
    with pytest.raises(ValueError):
        tp.canonical_json_bytes(float("nan"))
    with pytest.raises(ValueError):
        tp.canonical_json_bytes({1: "x"})
    with pytest.raises(ValueError):
        tp.canonical_json_bytes({"k": object()})


def test_predictive_proof_digest_is_unprefixed_sha256() -> None:
    proof = _proof("v8", "predictive_planning_proof_vector.json")
    assert tp._typed_digest(proof) == "sha256:" + proof["proofDigest"]

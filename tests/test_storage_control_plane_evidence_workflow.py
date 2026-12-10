"""The Storage Control Plane / Federation evidence contract after Wave 2.

The Python 5-MinIO runner that used to produce the storage-control-plane and
federation evidence files was retired in Wave 2 (archive tag
``archive/python-oracle-v<VERSION>``) together with its CI job; the native S3
transport and the Rust federation node cover that behaviour on every trigger. This
module keeps the contract that still has teeth: the federation evidence inventory
stays synchronised with the frozen typed-proof check names under
``compat/native-runtime``, the retired producer is optional-only, and the
evidence-assembly job still installs runtime dependencies before validating.
"""

from __future__ import annotations

import json
from pathlib import Path

from deepseek_infra.core.config import APP_VERSION
from deepseek_infra.infra.diagnostics.evidence_inventory import (
    FEDERATED_DR_REQUIRED_CHECKS,
    FEDERATED_REPLICA_REQUIRED_CHECKS,
    FEDERATION_RUNTIME_REQUIRED_CHECKS,
    FEDERATION_TRUST_REQUIRED_CHECKS,
    evidence_specs,
)
from scripts.native_runtime_contract import validate_corpus


ROOT = Path(__file__).resolve().parents[1]

# (inventory constant, manifest version, corpus file) — the frozen check names.
_FEDERATION_VECTORS = (
    (FEDERATION_TRUST_REQUIRED_CHECKS, "v12", "evidence/federation_trust_proof_vector.json"),
    (FEDERATED_REPLICA_REQUIRED_CHECKS, "v10", "evidence/federated_replica_proof_vector.json"),
    (FEDERATED_DR_REQUIRED_CHECKS, "v11", "evidence/federated_dr_proof_vector.json"),
)


def test_federation_evidence_inventory_is_synchronized_with_frozen_proof_vectors() -> None:
    for required, version, relative in _FEDERATION_VECTORS:
        validate_corpus(ROOT / "compat" / "native-runtime" / version / "manifest.json")
        fixture = json.loads((ROOT / "compat" / "native-runtime" / version / relative).read_text(encoding="utf-8"))
        assert tuple(fixture["check_names"]) == required, version
    # The runtime proof vector (v5) predates `check_names`; the inventory constant is
    # pinned by the Rust proof crate's frozen test instead, and must stay a 5-tuple
    # of non-empty check names that no other federation vector claims.
    assert len(FEDERATION_RUNTIME_REQUIRED_CHECKS) == 5
    claimed = {name for required, _, _ in _FEDERATION_VECTORS for name in required}
    assert not claimed & set(FEDERATION_RUNTIME_REQUIRED_CHECKS)
    validate_corpus(ROOT / "compat" / "native-runtime" / "v5" / "manifest.json")


def test_storage_control_plane_producer_is_not_ga_required_and_has_no_ci_job() -> None:
    producer = "storage-control-plane-minio-e2e"
    specs = [spec for spec in evidence_specs(required_only=False) if spec.producer == producer]
    assert len(specs) == 6
    for spec in specs:
        assert spec.tier == "exact-merge" and spec.required_for_ga is False, spec.path(APP_VERSION)
    assert all(spec.producer != producer for spec in evidence_specs())
    workflow = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    assert f"  {producer}:\n" not in workflow
    assert "--producer storage-control-plane-minio-e2e" not in workflow


def test_federation_proof_evidence_paths_stay_resolvable_for_the_committed_ga_bundle() -> None:
    """The released GA Evidence bundle references these paths; they must keep a spec."""
    by_path = {spec.path(APP_VERSION): spec for spec in evidence_specs(required_only=False)}
    for rel in (
        f"docs/evidence/federation-trust-proof-v{APP_VERSION}.json",
        f"docs/evidence/federated-replica-proof-v{APP_VERSION}.json",
        f"docs/evidence/federated-dr-proof-v{APP_VERSION}.json",
        f"docs/evidence/storage-control-plane-predictive-proof-v{APP_VERSION}.json",
        f"docs/evidence/storage-control-plane-autonomous-proof-v{APP_VERSION}.json",
    ):
        assert rel in by_path, rel
        assert by_path[rel].payload_kind == "proof"
        assert by_path[rel].scenario
        if "autonomous" not in rel:
            assert by_path[rel].required_checks, rel


def test_evidence_assembly_ci_installs_runtime_dependencies_before_validation() -> None:
    workflow = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    evidence_job = workflow.split("  evidence-assembly:\n", 1)[1].split("\n  release-package:", 1)[0]
    dependency_install = "python -m pip install -r requirements.txt"
    assembly = "python scripts/assemble_release_evidence.py"

    assert dependency_install in evidence_job
    assert evidence_job.index(dependency_install) < evidence_job.index(assembly)

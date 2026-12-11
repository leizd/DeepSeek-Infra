from __future__ import annotations

import json
import zipfile
from pathlib import Path

import pytest

from deepseek_infra.infra.diagnostics import release_manifest
from deepseek_infra.infra.diagnostics.evidence_assembly import (
    _validate_producer_directory,
    assemble_evidence,
    prepare_producer_artifact,
    validate_evidence_payload,
)
from deepseek_infra.infra.diagnostics.evidence_inventory import (
    evidence_paths,
    evidence_paths_for_producer,
    evidence_spec_by_path,
    evidence_specs,
)
from deepseek_infra.infra.diagnostics.evidence_manifest import sha256_of, validate_manifest_checksum
from deepseek_infra.infra.diagnostics import evidence_proof
from deepseek_infra.infra.diagnostics.authority import RUST_DATA_DOMAINS
from deepseek_infra.infra.diagnostics.native_docker_evidence import REQUIRED_GO_CONTROL_DOMAINS, REQUIRED_PARITY_COUNTERS, ZERO_METRICS
from deepseek_infra.infra.diagnostics.native_s3_evidence import REPORT_SCHEMA, REQUIRED_CASES
from scripts.verify_release_package import verify_release_package

ROOT = Path(__file__).resolve().parents[1]
VERSION = (ROOT / "VERSION").read_text(encoding="utf-8").strip()
REVISION = "a" * 40

# Typed proofs are replayed from the frozen compat vectors (the Python engine that
# produced them was retired in Wave 2; see typed_proof_contracts). Scenario -> vector.
_FROZEN_PROOF_VECTORS = {
    "real-two-fleet-four-minio-signed-federation-trust": ("v12", "federation_trust_proof_vector.json"),
    "real-two-fleet-four-minio-signed-federation-replica": ("v10", "federated_replica_proof_vector.json"),
    "real-two-fleet-four-minio-signed-federation-dr": ("v11", "federated_dr_proof_vector.json"),
}
_FROZEN_RUNTIME = ("v5", "federation_runtime_proof_vector.json")


def _frozen_proof(vector: tuple[str, str]) -> dict[str, object]:
    path = ROOT / "compat" / "native-runtime" / vector[0] / "evidence" / vector[1]
    proof: dict[str, object] = json.loads(path.read_text(encoding="utf-8"))["valid_proof"]
    assert proof["proofDigest"]
    return proof


def test_typed_proof_scenarios_are_all_served_by_frozen_vectors() -> None:
    """Every evidence scenario that requires a typed proof must map to a frozen vector,
    so the assembly test never depends on a retired Python proof builder."""
    from deepseek_infra.infra.diagnostics.evidence_inventory import FEDERATION_RUNTIME_REQUIRED_CHECKS

    scenarios = {spec.scenario for spec in evidence_specs(required_only=False) if spec.payload_kind == "proof" and spec.required_checks}
    assert scenarios == set(_FROZEN_PROOF_VECTORS) | {"real-three-minio-predictive-planning"}
    for scenario, vector in _FROZEN_PROOF_VECTORS.items():
        spec = next(s for s in evidence_specs(required_only=False) if s.scenario == scenario)
        proof = _frozen_proof(vector)
        checks = {
            check: {"status": "PASS", "evidence": _frozen_proof(_FROZEN_RUNTIME) if check in FEDERATION_RUNTIME_REQUIRED_CHECKS else proof}
            for check in spec.required_checks
        }
        assert all(not errors for errors in evidence_proof.validate_checks(checks).values()), scenario


def _context() -> dict[str, object]:
    return {
        "schemaVersion": 2,
        "version": VERSION,
        "testedRevision": REVISION,
        "sourceTreeDirty": False,
        "capturedAt": "2026-07-22T12:00:00Z",
        "generator": "scripts/capture_evidence_context.py",
        "repository": "leizd/DeepSeek-Infra",
        "workflowRunId": "123",
        "workflowAttempt": 1,
        "eventName": "push",
        "ref": "refs/heads/main",
    }


def _payload(*, revision: str = REVISION, ci_revision: str = REVISION) -> dict[str, object]:
    return {
        "version": VERSION,
        "status": "PASS",
        "testedRevision": revision,
        "sourceRevision": revision,
        "sourceTreeDirty": False,
        "releaseRevision": None,
        "ciRevision": ci_revision,
        "sourceContext": _context(),
        "generatedAt": "2026-07-22T12:01:00Z",
    }


def _docker_payload() -> dict[str, object]:
    runtime = {"testedRevision": REVISION, "sourceTreeDirty": False}
    witness = {"testedRevision": REVISION, "sourceTreeDirty": False, "workflowRunId": "123"}
    positive = {
        "status": "PASS", "PythonAndNodeRuntimeExecutablesAbsent": True, "reactEntryAndScriptsServed": True,
        "browser": {"rendered": True, "settingsInteraction": True, "pageErrors": []},
    }
    measurements = {
        name: {
            "value": 0, "samples": 1, "workload_operations": 10,
            "evidence": {"pythonProcessesObserved": [], "succeeded": {counter: 1 for counter in REQUIRED_PARITY_COUNTERS}},
        } for name in ZERO_METRICS
    }
    return {
        **_payload(),
        "schema": "native-docker-release-evidence-v1",
        "reports": {
            "image": {"sourceCommit": REVISION, "sourceTreeDirty": False, "status": "PASS", "runId": "123",
                      "cases": {"positive": positive, "legacy-seed": {"status": "PASS"}, "missing-bundle": {"status": "PASS"}}},
            "package": {**runtime, "status": "PASS", "zeroPythonBundleVerified": True,
                        "zeroPythonArchiveVerified": True, "boot": {"booted": True}},
            "zeroInvariants": {**runtime, "topologyMode": "full_stack", "authorityMode": "python_disabled", "measurements": measurements},
            "goCutover": {"schema": "native-control-domain-cutover-v1", "sourceContext": witness, "status": "PASS",
                          "domains": {"policy": {}},
                          "additionalControlDomains": {"status": "PASS", "domains": {d: {} for d in REQUIRED_GO_CONTROL_DOMAINS}}},
            "rustCutover": {"schema": "native-rust-store-cutover-v1", "sourceContext": witness, "status": "PASS",
                            "domains": {d: {} for d in RUST_DATA_DOMAINS}, "mechanicalDenialsVerified": len(RUST_DATA_DOMAINS)},
        },
    }


@pytest.mark.parametrize("hole", [
    "browser", "samples", "parity", "go", "rust", "revision",
    "schema", "inventory", "image", "python", "workload", "mode", "run", "boot",
])
def test_native_docker_payload_fails_closed(tmp_path: Path, hole: str) -> None:
    payload = _docker_payload()
    reports = payload["reports"]
    assert isinstance(reports, dict)
    if hole == "browser":
        reports["image"]["cases"]["positive"].pop("browser")
    elif hole == "samples":
        reports["zeroInvariants"]["measurements"]["pythonProductionHttpRequests"]["samples"] = 0
    elif hole == "parity":
        reports["zeroInvariants"]["measurements"]["pythonProductionHttpRequests"]["evidence"]["succeeded"].clear()
    elif hole == "go":
        reports["goCutover"]["additionalControlDomains"]["domains"].clear()
    elif hole == "rust":
        reports["rustCutover"]["mechanicalDenialsVerified"] = 0
    elif hole == "revision":
        reports["package"]["testedRevision"] = "stale"
    elif hole == "schema":
        payload["schema"] = "unrecognized"
    elif hole == "inventory":
        reports.pop("package")
    elif hole == "image":
        reports["image"]["cases"].pop("legacy-seed")
    elif hole == "python":
        reports["zeroInvariants"]["measurements"]["pythonProductionHttpRequests"]["evidence"]["pythonProcessesObserved"] = ["python"]
    elif hole == "workload":
        reports["zeroInvariants"]["measurements"]["pythonProductionHttpRequests"]["workload_operations"] = 0
    elif hole == "mode":
        reports["zeroInvariants"]["authorityMode"] = "shadow"
    elif hole == "run":
        reports["goCutover"]["sourceContext"] = {**reports["goCutover"]["sourceContext"], "workflowRunId": "old"}
    else:
        reports["package"]["boot"]["booted"] = False
    path = tmp_path / "native-docker.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    spec = next(spec for spec in evidence_specs() if spec.producer == "docker")
    assert validate_evidence_payload(path, spec, version=VERSION, context=_context(), github_sha=REVISION)


def _producer_downloads(tmp_path: Path) -> tuple[Path, Path]:
    source = tmp_path / "source"
    downloads = tmp_path / "downloads"
    for spec in evidence_specs():
        path = source / spec.path(VERSION)
        path.parent.mkdir(parents=True, exist_ok=True)
        payload = _docker_payload() if spec.producer == "docker" else _payload()
        if spec.producer == "native-s3-transport":
            payload.update(schema=REPORT_SCHEMA, ok=True, steps=[
                {"name": name, "exitCode": 0, "passedCases": sorted(cases)} for name, cases in REQUIRED_CASES.items()
            ])
        path.write_text(json.dumps(payload) + "\n", encoding="utf-8")
    for producer in dict.fromkeys(spec.producer for spec in evidence_specs()):
        prepare_producer_artifact(
            source,
            downloads / f"evidence-producer-{producer}",
            producer=producer,
            version=VERSION,
            context=_context(),
            github_sha=REVISION,
        )
    return source, downloads


def _assembled(tmp_path: Path) -> Path:
    _, downloads = _producer_downloads(tmp_path)
    output = tmp_path / "release-evidence"
    assemble_evidence(downloads, output, version=VERSION, context=_context(), github_sha=REVISION)
    return output


def test_inventory_has_unique_paths_and_release_manifest_uses_it() -> None:
    paths = evidence_paths(VERSION)
    assert len(paths) == len(set(paths))
    expected = (
        *paths,
        f"docs/evidence/evidence-source-context-v{VERSION}.json",
        f"docs/evidence/evidence-manifest-v{VERSION}.json",
        f"docs/evidence/evidence-manifest-v{VERSION}.json.sha256",
    )
    assert release_manifest.DEFAULT_EVIDENCE_PATHS == expected


def test_inventory_exposes_optional_evidence_without_promoting_it_to_ga() -> None:
    optional_path = f"docs/evidence/python-coverage-stability-v{VERSION}.json"
    assert optional_path not in evidence_paths(VERSION)
    assert optional_path in evidence_paths(VERSION, required_only=False)
    assert evidence_paths_for_producer("test", VERSION, required_only=False) == (optional_path,)
    assert evidence_spec_by_path(VERSION, required_only=False)[optional_path].tier == "optional"


def test_producer_must_write_its_own_provenance(tmp_path: Path) -> None:
    spec = next(spec for spec in evidence_specs() if spec.producer == "frontend")
    path = tmp_path / spec.path(VERSION)
    path.parent.mkdir(parents=True)
    path.write_text(json.dumps({"version": VERSION, "status": "PASS"}), encoding="utf-8")
    with pytest.raises(ValueError, match="testedRevision"):
        prepare_producer_artifact(
            tmp_path,
            tmp_path / "staged",
            producer="frontend",
            version=VERSION,
            context=_context(),
            github_sha=REVISION,
        )


def test_assembly_rejects_missing_producer_and_artifact_collision(tmp_path: Path) -> None:
    _, downloads = _producer_downloads(tmp_path)
    missing_dir = downloads / "evidence-producer-rust-coverage"
    renamed = downloads / "held-rust-coverage"
    missing_dir.rename(renamed)
    with pytest.raises(ValueError, match="missing required producer Artifact"):
        assemble_evidence(downloads, tmp_path / "missing-output", version=VERSION, context=_context(), github_sha=REVISION)
    renamed.rename(missing_dir)

    foreign = next(spec for spec in evidence_specs() if spec.producer == "rust-coverage")
    target = downloads / "evidence-producer-frontend" / foreign.path(VERSION)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(_payload()), encoding="utf-8")
    with pytest.raises(ValueError, match="ownership mismatch"):
        assemble_evidence(downloads, tmp_path / "collision-output", version=VERSION, context=_context(), github_sha=REVISION)


def test_archived_producers_are_not_staged_as_current_evidence(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="unknown or empty Evidence producer"):
        prepare_producer_artifact(
            tmp_path, tmp_path / "staged", producer="storage-control-plane-minio-e2e", version=VERSION,
            context=_context(), github_sha=REVISION,
        )


def test_assembly_rejects_revision_and_ci_mismatch(tmp_path: Path) -> None:
    source, _ = _producer_downloads(tmp_path)
    spec = next(spec for spec in evidence_specs() if spec.producer == "frontend")
    path = source / spec.path(VERSION)
    path.write_text(json.dumps(_payload(revision="b" * 40, ci_revision="c" * 40)), encoding="utf-8")
    with pytest.raises(ValueError, match="testedRevision"):
        prepare_producer_artifact(
            source,
            tmp_path / "bad-revision",
            producer="frontend",
            version=VERSION,
            context=_context(),
            github_sha=REVISION,
        )

    path.write_text(json.dumps(_payload(ci_revision="c" * 40)), encoding="utf-8")
    with pytest.raises(ValueError, match="ciRevision"):
        prepare_producer_artifact(
            source,
            tmp_path / "bad-ci-revision",
            producer="frontend",
            version=VERSION,
            context=_context(),
            github_sha=REVISION,
        )


def test_producer_payload_and_staging_guards_fail_closed(tmp_path: Path) -> None:
    spec = next(spec for spec in evidence_specs() if spec.producer == "frontend")
    payload_path = tmp_path / "payload.json"
    payload_path.write_text("not-json", encoding="utf-8")
    assert "invalid Evidence" in validate_evidence_payload(
        payload_path,
        spec,
        version=VERSION,
        context=_context(),
        github_sha=REVISION,
    )[0]

    payload_path.write_text("{}", encoding="utf-8")
    errors = validate_evidence_payload(payload_path, spec, version=VERSION, context=_context(), github_sha=REVISION)
    for fragment in ("version mismatch", "status is not PASS", "generatedAt missing", "ciRevision"):
        assert any(fragment in error for error in errors), fragment

    with pytest.raises(ValueError, match="unknown or empty"):
        prepare_producer_artifact(tmp_path, tmp_path / "unknown", producer="not-a-producer", version=VERSION, context=_context(), github_sha=REVISION)
    existing = tmp_path / "existing"
    existing.mkdir()
    with pytest.raises(ValueError, match="output already exists"):
        prepare_producer_artifact(tmp_path, existing, producer="frontend", version=VERSION, context=_context(), github_sha=REVISION)
    with pytest.raises(ValueError, match="missing owned Evidence"):
        prepare_producer_artifact(tmp_path, tmp_path / "missing", producer="frontend", version=VERSION, context=_context(), github_sha=REVISION)


def test_producer_descriptor_validation_reports_metadata_and_ownership_errors(tmp_path: Path) -> None:
    producer = "frontend"
    directory = tmp_path / "producer"
    paths, errors = _validate_producer_directory(
        directory,
        producer=producer,
        version=VERSION,
        context=_context(),
        github_sha=REVISION,
    )
    assert paths == [] and errors == [f"missing producer descriptor: {producer}"]

    directory.mkdir()
    (directory / "producer.json").write_text("[]", encoding="utf-8")
    _, errors = _validate_producer_directory(directory, producer=producer, version=VERSION, context=_context(), github_sha=REVISION)
    assert "invalid producer descriptor" in errors[0]

    source = tmp_path / "source"
    for spec in evidence_specs():
        if spec.producer == producer:
            path = source / spec.path(VERSION)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(_payload()) + "\n", encoding="utf-8")
    valid = tmp_path / "valid"
    prepare_producer_artifact(source, valid, producer=producer, version=VERSION, context=_context(), github_sha=REVISION)
    descriptor_path = valid / "producer.json"
    descriptor = json.loads(descriptor_path.read_text(encoding="utf-8"))
    descriptor.update(producer="other", version="wrong", testedRevision="wrong", paths=[], sha256={})
    descriptor_path.write_text(json.dumps(descriptor), encoding="utf-8")
    extra = valid / "extra.json"
    extra.write_text("{}", encoding="utf-8")
    _, errors = _validate_producer_directory(valid, producer=producer, version=VERSION, context=_context(), github_sha=REVISION)
    for fragment in ("ownership mismatch", "version mismatch", "revision mismatch", "path inventory mismatch", "artifact ownership mismatch", "checksum mismatch"):
        assert any(fragment in error for error in errors), fragment


def test_assembly_writes_detached_checksum_and_rejects_tampering(tmp_path: Path) -> None:
    output = _assembled(tmp_path)
    preflight = json.loads((output / f"preflight-v{VERSION}.json").read_text(encoding="utf-8"))
    assert preflight["checks"]["nativeS3ProviderExecutionsValidated"] == "PASS"
    assert "assembledEvidenceIncludesExactAutonomousProof" not in preflight["checks"]
    manifest = output / "docs" / "evidence" / f"evidence-manifest-v{VERSION}.json"
    assert validate_manifest_checksum(manifest) == []
    manifest.write_text(manifest.read_text(encoding="utf-8") + " ", encoding="utf-8")
    assert "detached checksum mismatch" in validate_manifest_checksum(manifest)[0]


def test_package_validation_rejects_evidence_modified_after_manifest(tmp_path: Path) -> None:
    output = _assembled(tmp_path)
    archive = tmp_path / "dist" / f"deepseek-infra-{VERSION}.zip"
    release_path = tmp_path / "release-manifest.json"
    _write_release_zip(output, archive)
    _release_manifest(output, archive, release_path)
    evidence = output / evidence_paths(VERSION)[0]
    evidence.write_text(evidence.read_text(encoding="utf-8") + " ", encoding="utf-8")

    errors = verify_release_package(archive, release_path, output, version=VERSION, expected_revision=REVISION)

    assert any("evidence checksum mismatch" in error for error in errors)


def _write_release_zip(output: Path, archive: Path, *, omit: str = "") -> None:
    archive.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as package:
        for path in output.rglob("*"):
            if not path.is_file():
                continue
            rel = path.relative_to(output).as_posix()
            if rel != omit:
                package.write(path, rel)


def _release_manifest(output: Path, archive: Path, target: Path) -> None:
    evidence_manifest = output / "docs" / "evidence" / f"evidence-manifest-v{VERSION}.json"
    evidence_data = json.loads(evidence_manifest.read_text(encoding="utf-8"))
    payload = release_manifest.build_manifest(
        version=VERSION,
        commit=REVISION,
        python_version="3.12",
        coverage_gate="95%",
        eval_report="evals/reports/latest.json",
        agent_report="evals/reports/agent-latest.json",
        artifact=archive,
        sha256=sha256_of(archive),
        evidence_manifest={
            "path": f"docs/evidence/evidence-manifest-v{VERSION}.json",
            "sha256": sha256_of(evidence_manifest),
            "artifactCount": len(evidence_data["artifacts"]),
            "testedRevision": REVISION,
        },
    )
    target.write_text(json.dumps(payload), encoding="utf-8")


def test_release_package_requires_complete_byte_identical_evidence(tmp_path: Path) -> None:
    output = _assembled(tmp_path)
    archive = tmp_path / "dist" / f"deepseek-infra-{VERSION}.zip"
    release_path = tmp_path / "release-manifest.json"
    _write_release_zip(output, archive)
    _release_manifest(output, archive, release_path)
    assert verify_release_package(
        archive,
        release_path,
        output,
        version=VERSION,
        expected_revision=REVISION,
    ) == []

    omitted = evidence_paths(VERSION)[0]
    incomplete = tmp_path / "dist" / "incomplete.zip"
    _write_release_zip(output, incomplete, omit=omitted)
    _release_manifest(output, incomplete, release_path)
    errors = verify_release_package(incomplete, release_path, output, version=VERSION, expected_revision=REVISION)
    assert any("missing required Evidence" in error for error in errors)

    external = output / evidence_paths(VERSION)[1]
    external.write_text(external.read_text(encoding="utf-8") + " ", encoding="utf-8")
    _release_manifest(output, archive, release_path)
    errors = verify_release_package(archive, release_path, output, version=VERSION, expected_revision=REVISION)
    assert any("differs from assembled Artifact" in error for error in errors)


def test_release_package_rejects_release_manifest_inventory_drift(tmp_path: Path) -> None:
    output = _assembled(tmp_path)
    archive = tmp_path / "dist" / f"deepseek-infra-{VERSION}.zip"
    release_path = tmp_path / "release-manifest.json"
    _write_release_zip(output, archive)
    _release_manifest(output, archive, release_path)
    manifest = json.loads(release_path.read_text(encoding="utf-8"))
    manifest["evidence"] = manifest["evidence"][:-1]
    release_path.write_text(json.dumps(manifest), encoding="utf-8")

    errors = verify_release_package(archive, release_path, output, version=VERSION, expected_revision=REVISION)

    assert "release manifest Evidence inventory mismatch" in errors

def test_current_assembly_rejects_invalid_request_context(tmp_path: Path) -> None:
    output = tmp_path / "out"
    output.mkdir()
    with pytest.raises(ValueError, match="output already exists"):
        assemble_evidence(tmp_path, output, version=VERSION, context=_context(), github_sha=REVISION)
    output.rmdir()
    with pytest.raises(ValueError, match="requires GITHUB_SHA"):
        assemble_evidence(tmp_path, output, version=VERSION, context=_context(), github_sha="unknown")
    with pytest.raises(ValueError, match="schema-v2"):
        assemble_evidence(tmp_path, output, version=VERSION, context={**_context(), "schemaVersion": 1}, github_sha=REVISION)
    assert not output.exists()


def test_historical_release_inventories_match_recorded_paths() -> None:
    fixture = ROOT / "release/native-runtime-evidence-5.0/evidence-manifest-7c0713cc.json"
    stored = json.loads(fixture.read_text(encoding="utf-8"))
    assert evidence_paths(stored["version"], tested_revision=stored["testedRevision"]) == tuple(
        row["path"] for row in stored["artifacts"]
    )

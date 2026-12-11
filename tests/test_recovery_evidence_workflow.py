"""Recovery-evidence CI contract after Wave 2.

The Python 5-MinIO harness jobs (packed-delta / object-set / replica-healing /
recovery-fault / storage-control-plane) were removed from ``ci.yml``: they drove the
backup and federation engine retired in Wave 2 (archive tag
``archive/python-oracle-v<VERSION>``) through scripts and tests that no longer exist.
This module pins the contract that replaced them.
"""

from __future__ import annotations

from pathlib import Path

from deepseek_infra.core.config import APP_VERSION
from deepseek_infra.infra.diagnostics.evidence_inventory import evidence_producers, evidence_specs, ARCHIVED_RELEASE_REVISION, evidence_paths

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
RETIRED_JOBS = ("packed-delta-s3-e2e", "object-set-s3-e2e", "recovery-fault-evidence", "replica-healing-s3-e2e", "storage-control-plane-minio-e2e")
RETIRED_PRODUCERS = RETIRED_JOBS


def test_retired_python_minio_jobs_are_gone_from_the_workflow() -> None:
    for job in RETIRED_JOBS:
        assert f"  {job}:\n" not in WORKFLOW, job
        assert f"      - {job}\n" not in WORKFLOW, job
        assert f"RC_CI_{job.upper().replace('-', '_')}" not in WORKFLOW, job
    for script in ("run_object_set_s3_e2e.py", "run_recovery_fault_evidence.py", "run_storage_control_plane_minio_e2e.py", "run_packed_delta_s3_e2e.py", "run_replica_healing_s3_e2e.py"):
        assert script not in WORKFLOW, script


def test_retired_producers_are_registered_as_optional_evidence_only() -> None:
    """Their paths stay resolvable for the released Evidence bundle, but no
    release is required to reproduce them and no job is expected to upload them."""
    required = {spec.producer for spec in evidence_specs()}
    optional = {spec.producer for spec in evidence_specs(required_only=False)}
    assert required.isdisjoint(RETIRED_PRODUCERS)
    assert set(RETIRED_PRODUCERS) <= optional
    for producer in RETIRED_PRODUCERS:
        for spec in evidence_specs(required_only=False):
            if spec.producer == producer:
                # Historical tier is kept so the released GA bundle still revalidates;
                # only the GA requirement is lifted.
                assert spec.tier == "exact-merge" and spec.required_for_ga is False, spec.path(APP_VERSION)
    # Every GA-required producer is a non-retired producer (optional-only producers such
    # as `test`'s coverage-stability report are allowed to exist besides them).
    assert set(evidence_producers()) <= set(evidence_producers(required_only=False)) - set(RETIRED_PRODUCERS)


def test_released_inventory_keeps_historical_evidence_paths() -> None:
    current = set(evidence_paths(APP_VERSION))
    released = set(evidence_paths(APP_VERSION, tested_revision=ARCHIVED_RELEASE_REVISION))
    old_producers = {spec.path(APP_VERSION) for spec in evidence_specs(required_only=False) if spec.producer in RETIRED_PRODUCERS}
    assert released - current == old_producers
    assert current - released == {f"docs/evidence/native-s3-provider-recovery-v{APP_VERSION}.json"}


def test_native_s3_transport_is_the_default_trigger_replacement() -> None:
    """`native-s3-transport` runs on every trigger, needs no legacy job, and exercises
    the real MinIO transport, two-fleet federation SIGKILL/rotation and Go recovery."""
    assert "  native-s3-transport:\n" in WORKFLOW
    start = WORKFLOW.index("  native-s3-transport:\n")
    # find the next top-level job
    import re

    nxt = re.search(r"^  [a-z][a-z0-9-]*:\n", WORKFLOW[start + 1 :], re.M)
    block = WORKFLOW[start : start + 1 + nxt.start()] if nxt else WORKFLOW[start:]
    assert "    needs: [evidence-context, release-version]\n" in block
    assert "if: github.event_name" not in block
    assert "python scripts/run_native_s3_e2e.py" in block
    assert "cargo test --locked --manifest-path rust/Cargo.toml -p deepseek-storage --features s3 --lib --test s3_transport" in block
    assert "requirements-s3-e2e.txt" in block
    assert "--producer native-s3-transport" in block
    assert "evidence-producer-native-s3-transport" in block
    assert "native-s3-transport" in evidence_producers()
    assert 'test "$RC_CI_NATIVE_S3_TRANSPORT" = "success"' in WORKFLOW
    for job in RETIRED_JOBS:
        assert job not in block


def test_no_workflow_need_points_at_a_undefined_job() -> None:
    import re

    import yaml

    document = yaml.safe_load(WORKFLOW)
    jobs = document["jobs"]
    for name, spec in jobs.items():
        needs = spec.get("needs") or []
        needs = [needs] if isinstance(needs, str) else needs
        for dep in needs:
            assert dep in jobs, (name, dep)
        text = str(spec)
        for ref in re.findall(r"needs\[['\"]?([\w-]+)['\"]?\]", text):
            assert ref in jobs, (name, ref)

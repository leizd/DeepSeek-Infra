"""Legacy-format migration fixtures exercised without native builds."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from deepseek_infra.core.errors import AppError
from deepseek_infra.infra.native_runtime import legacy_control_checkpoint as checkpoint
from scripts import verify_native_control_domain_cutover as control
from scripts import verify_native_rust_store_cutover as stores


ROOT = Path(__file__).resolve().parents[1]


def test_released_control_checkpoint_digest_and_secret_projection() -> None:
    fixture = ROOT / "compat/native-runtime/v1/control/authority_checkpoints.json"
    for record in json.loads(fixture.read_text(encoding="utf-8"))["checkpoints"]:
        checkpoint.verify_authority_checkpoint_integrity(record)
        for key, error in (
            ("schema", "schema-mismatch"),
            ("authorityGeneration", "invalid-generation"),
            ("payloadDigest", "payload-digest-mismatch"),
            ("digest", "digest-mismatch"),
        ):
            with pytest.raises(AppError, match=error):
                checkpoint.verify_authority_checkpoint_integrity({**record, key: None})

    sample = {
        "targetId": "minio-test",
        "opaqueMetadata": {},
        "credentialReference": "env:TEST_PROFILE",
        "credentialProvider": {"providerType": "environment", "secretAccessKey": "example"},
        "accessKey": "example",
        "replicaPolicy": [{"token": "example", "mode": "keep"}],
    }
    assert checkpoint.sanitize_target_for_authority(sample) == {
        "targetId": "minio-test",
        "credentialReference": "env:TEST_PROFILE",
    }
    projected = checkpoint.sanitize_policy_for_authority(sample)
    assert projected["replicaPolicy"] == [{"mode": "keep"}]
    assert projected["credentialProvider"] == {"type": "environment"}


@pytest.mark.parametrize("domain", ["policy", "target"])
def test_archived_control_seed_builds_a_fenced_source(tmp_path: Path, domain: str) -> None:
    result = control._seed_isolated_python_source(tmp_path / domain, domain, "wave2-test-transfer")
    assert result["controlDb"].is_file()
    assert result["manifestPath"].is_file()
    assert result["manifest"]["transferId"] == "wave2-test-transfer"
    assert result["manifest"]["rows"]
    checkpoint.verify_authority_checkpoint_integrity(result["checkpoint"])


def test_archived_fixture_seed_covers_all_rust_store_denials(tmp_path: Path) -> None:
    result = stores.seed_legacy_stores(tmp_path / "legacy")
    assert result["mechanicalDenialsVerified"] == 40
    assert result["backupIds"] == ["bk-legacy-1", "bk-legacy-2"]

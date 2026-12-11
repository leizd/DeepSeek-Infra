"""Read historical evidence and use its original semantic validator."""

from __future__ import annotations

import json
import subprocess
from functools import lru_cache
from pathlib import Path
from typing import Any

from scripts.archived_workspace_oracle import run_source

EVIDENCE_PROOF_SCHEMA = "evidence-proof-v2"
EVIDENCE_PROOF_SCHEMA_V3 = "evidence-proof-v3"
EVIDENCE_PROOF_SCHEMA_V1 = "evidence-proof-v1"


def load_evidence_proof(path: Path | str, *, expected_scenario: str | None = None) -> dict[str, Any]:
    raw = Path(path).read_text(encoding="utf-8")
    data = json.loads(raw)
    if not isinstance(data, dict):
        raise ValueError("evidence-proof-must-be-object")
    schema = str(data.get("schema") or "")
    if schema not in {EVIDENCE_PROOF_SCHEMA, EVIDENCE_PROOF_SCHEMA_V3, EVIDENCE_PROOF_SCHEMA_V1}:
        raise ValueError(f"evidence-proof-schema-mismatch:{schema}")
    if not isinstance(data.get("checks"), dict):
        raise ValueError("evidence-proof-checks-required")
    if expected_scenario is not None and str(data.get("scenario") or "") != expected_scenario:
        raise ValueError(
            f"evidence-proof-scenario-mismatch:expected={expected_scenario}:got={data.get('scenario')}"
        )
    return data


def validate_check(check_name: str, item: dict[str, Any]) -> list[str]:
    return validate_checks({check_name: item})[check_name]


def validate_checks(checks: dict[str, Any]) -> dict[str, list[str]]:
    valid = {name: item for name, item in checks.items() if isinstance(item, dict)}
    observed = _validate_archive(json.dumps(valid, sort_keys=True)) if valid else {}
    return {
        name: list(observed.get(name, ("archived-proof-validation-unavailable",))) if name in valid else ["invalid-check"]
        for name in checks
    }


@lru_cache(maxsize=128)
def _validate_archive(payload: str) -> dict[str, tuple[str, ...]]:
    try:
        witness = run_source(
            "import json, sys; from deepseek_infra.infra.workspace.evidence_proof import validate_check; "
            "print(json.dumps({name: validate_check(name, item) for name, item in json.load(sys.stdin).items()}))",
            [], stdin=payload,
        )
        result = json.loads(witness.stdout) if witness.returncode == 0 else None
    except (OSError, ValueError, subprocess.SubprocessError):
        result = None
    if not isinstance(result, dict):
        return {}
    return {
        name: tuple(errors) for name, errors in result.items()
        if isinstance(errors, list) and all(isinstance(message, str) for message in errors)
    }

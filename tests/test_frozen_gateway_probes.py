from __future__ import annotations

import json
from pathlib import Path

import pytest

from scripts import check_frozen_gateway_probes as checker


def test_frozen_gateway_probes_require_matching_current_outputs(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    expected = json.loads(checker.FIXTURE.read_text(encoding="utf-8"))["probes"]
    called: list[str] = []

    def probe(argv: list[str], *, timeout: int) -> bytes:
        name = Path(argv[0]).stem.removesuffix("_parity_probe")
        called.append(name)
        return json.dumps(expected[name]).encode()

    monkeypatch.setattr(checker.subprocess, "check_output", probe)
    args = ["--examples", str(tmp_path)]
    assert checker.main(args) == 0
    assert tuple(called) == checker.PROBES
    expected["title"] = {}
    assert checker.main(args) == 1


def test_modified_fixture_fails_before_launching_native_examples(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    fixture = tmp_path / "forged.json"
    fixture.write_text("{}", encoding="utf-8")
    monkeypatch.setattr(checker, "FIXTURE", fixture)
    assert checker.main(["--examples", str(tmp_path)]) == 1

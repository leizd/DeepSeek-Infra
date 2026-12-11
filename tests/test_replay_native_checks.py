"""Candidate fixture wiring for the archived native test harness."""

from __future__ import annotations

import runpy
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest


ROOT = Path(__file__).resolve().parents[1]


def test_replay_exposes_candidate_browser_and_media_fixtures(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "scripts"))
    script = ROOT / "scripts/replay_native_checks.py"
    main = runpy.run_path(str(script))["main"]
    monkeypatch.setattr(sys, "argv", [str(script), "browser-engine-parity"])
    monkeypatch.setitem(main.__globals__, "sys", SimpleNamespace(platform="linux", executable=sys.executable))
    revision = "f" * 40
    monkeypatch.setenv("GITHUB_ACTIONS", "true")
    monkeypatch.setenv("GITHUB_SHA", revision)
    git_values = {"HEAD": revision, "--porcelain": "", "--absolute-git-dir": str(ROOT / ".git")}
    monkeypatch.setitem(main.__globals__, "git_value", lambda *args: git_values[args[-1]])

    links: dict[Path, Path] = {}

    def remember_link(link: Path, target: Path, *, target_is_directory: bool) -> None:
        assert link.parent.is_dir() and target_is_directory == target.is_dir()
        links[link] = target

    def run_probe(command: list[str], *, cwd: Path, env: dict[str, str], check: bool) -> SimpleNamespace:
        snapshot = Path(env["DEEPSEEK_INFRA_ROOT"])
        assert cwd == ROOT and Path(command[1]).is_file() and not check
        fixtures = links[snapshot / "tests/fixtures"]
        assert fixtures == ROOT / "tests/fixtures"
        assert (fixtures / "browser/basic.html").is_file()
        assert (fixtures / "native_media_library_read_v1.json").is_file()
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(Path, "symlink_to", remember_link)
    monkeypatch.setitem(main.__globals__, "subprocess", SimpleNamespace(run=run_probe))
    assert main() == 0

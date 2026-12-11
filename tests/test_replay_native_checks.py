"""Candidate fixture wiring for the archived native test harness."""

from __future__ import annotations

import runpy
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest


ROOT = Path(__file__).resolve().parents[1]


@pytest.mark.parametrize("tool", ["browser-engine-parity", "probe-pairs", "verify_agent_signing_process"])
def test_replay_uses_candidate_fixtures(monkeypatch: pytest.MonkeyPatch, tool: str) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "scripts"))
    script = ROOT / "scripts/replay_native_checks.py"
    main = runpy.run_path(str(script))["main"]
    monkeypatch.setattr(sys, "argv", [str(script), tool])
    monkeypatch.setitem(main.__globals__, "sys", SimpleNamespace(platform="linux", executable=sys.executable))
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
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
        if tool == "verify_agent_signing_process":
            module = snapshot / "go"
            assert module not in links
            assert module.resolve() == module
            committed = subprocess.check_output(["git", "show", f"{revision}:go/go.mod"], cwd=ROOT, text=True, encoding="utf-8")
            assert (module / "go.mod").read_text(encoding="utf-8") == committed
        if tool == "probe-pairs":
            browser = snapshot / "tasks/native-runtime/browser_page_parity_probe.py"
            reference = browser.with_suffix(".archived.py")
            assert reference.is_file()
            reference.write_text("def main():\n    print(REPO.as_posix())\n    return 0\n", encoding="utf-8")
            replayed = subprocess.run(
                [sys.executable, str(browser)], cwd=cwd, env=env,
                capture_output=True, text=True, timeout=30, check=True,
            )
            assert replayed.stdout.strip() == ROOT.as_posix()
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(Path, "symlink_to", remember_link)
    monkeypatch.setitem(main.__globals__, "subprocess", SimpleNamespace(run=run_probe))
    assert main() == 0

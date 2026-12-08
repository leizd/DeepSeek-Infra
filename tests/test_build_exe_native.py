"""Tests for native zero-Python desktop/bundle packaging in scripts/build_exe.py."""

from __future__ import annotations

from pathlib import Path

import pytest

from scripts import build_exe


def _seed_workspace_and_bins(root: Path, *, windows: bool | None = None) -> Path:
    ui_dir = root / "static" / "ui"
    ui_dir.mkdir(parents=True, exist_ok=True)
    (ui_dir / "index.html").write_text("<html><body>DeepSeek UI</body></html>", encoding="utf-8")
    (root / "skills" / "demo").mkdir(parents=True, exist_ok=True)
    (root / "skills" / "demo" / "SKILL.md").write_text("# Demo\n", encoding="utf-8")
    (root / "evals" / "golden" / "skills").mkdir(parents=True, exist_ok=True)
    (root / "evals" / "golden" / "skills" / "skill_eval_cases.jsonl").write_text("{}\n", encoding="utf-8")
    (root / "VERSION").write_text("5.0.0\n", encoding="utf-8")

    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    for stem in (*build_exe.NATIVE_REQUIRED_BINARIES, *build_exe.NATIVE_OPTIONAL_HELPERS):
        exe = bin_dir / build_exe.executable_name(stem, windows=windows)
        exe.write_bytes(b"ELF-OR-PE-STUB")
    return bin_dir


def test_build_native_bundle_stages_zero_python_artifacts(tmp_path: Path) -> None:
    bin_dir = _seed_workspace_and_bins(tmp_path)
    out_dir = tmp_path / "dist"

    bundle_dir = build_exe.build_native_bundle(
        root=tmp_path,
        output_dir=out_dir,
        binaries_dir=bin_dir,
        skip_frontend_build=True,
        clean=True,
    )

    assert bundle_dir == (out_dir / build_exe.APP_NAME).resolve()
    assert (out_dir / build_exe.LEGACY_NAME).is_dir()
    assert (bundle_dir / "static" / "ui" / "index.html").is_file()
    assert (bundle_dir / "VERSION").read_text(encoding="utf-8").strip() == (tmp_path / "VERSION").read_text(encoding="utf-8").strip()
    for stem in build_exe.NATIVE_REQUIRED_BINARIES:
        assert (bundle_dir / "bin" / build_exe.executable_name(stem)).is_file()
    build_exe.verify_zero_python_bundle(bundle_dir)
    build_exe.verify_zero_python_bundle(out_dir / build_exe.LEGACY_NAME)


def test_verify_zero_python_bundle_fails_closed_on_python_or_node(tmp_path: Path) -> None:
    bin_dir = _seed_workspace_and_bins(tmp_path)
    bundle_dir = build_exe.build_native_bundle(
        root=tmp_path,
        output_dir=tmp_path / "dist",
        name="CustomNative",
        binaries_dir=bin_dir,
        skip_frontend_build=True,
    )

    (bundle_dir / "leak.py").write_text("print('leak')\n", encoding="utf-8")
    with pytest.raises(RuntimeError, match="zero-Python native bundle check failed"):
        build_exe.verify_zero_python_bundle(bundle_dir)
    (bundle_dir / "leak.py").unlink()

    (bundle_dir / "bin" / "python311.dll").write_bytes(b"dll")
    with pytest.raises(RuntimeError, match="forbidden runtime binary"):
        build_exe.verify_zero_python_bundle(bundle_dir)


def test_legacy_pyinstaller_requires_explicit_env_opt_in(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.delenv("DEEPSEEK_LEGACY_PYTHON", raising=False)
    assert build_exe.main(["--legacy-pyinstaller"]) == 2

    missing_root = tmp_path / "empty"
    missing_root.mkdir()
    monkeypatch.setattr(build_exe, "PROJECT_ROOT", missing_root)
    assert build_exe.main(["--skip-frontend-build"]) == 1

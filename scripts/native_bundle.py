"""Stage zero-Python native Go + Rust bundles for DeepSeek Infra.

Usage:

    python scripts/native_bundle.py --binaries-dir bin

Stages a self-contained native bundle (`deepseek-launch`, `deepseek-desktop`,
`deepseekd`, `deepseek-worker`, `deepseek-gateway`, `deepseek-federation-node`,
plus `static/`, `skills/`, `evals/golden/skills/`, and `VERSION`) under
``dist/DeepSeekInfra/`` and fails closed if any Python or Node runtime file is
present inside the staged bundle.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parents[1]
APP_NAME = "DeepSeekInfra"
LEGACY_NAME = "DeepSeekMobile"
STATIC_DIR = PROJECT_ROOT / "static"
FRONTEND_BUILD_SCRIPT = PROJECT_ROOT / "scripts" / "build_frontend.py"
NATIVE_REQUIRED_BINARIES = (
    "deepseek-launch",
    "deepseek-desktop",
    "deepseekd",
    "deepseek-worker",
    "deepseek-gateway",
    "deepseek-federation-node",
)
NATIVE_OPTIONAL_HELPERS = (
    "backup-crypto",
    "deepseek-backup",
)
FORBIDDEN_PYTHON_SUFFIXES = frozenset({".py", ".pyc", ".pyo", ".pyw", ".pyd", ".whl"})
FORBIDDEN_RUNTIME_PREFIXES = ("python", "libpython", "pypy", "node", "npm")


def executable_name(stem: str, *, windows: bool | None = None) -> str:
    is_win = (os.name == "nt") if windows is None else windows
    return f"{stem}.exe" if is_win and not stem.endswith(".exe") else stem


def verify_zero_python_bundle(bundle_dir: Path) -> None:
    """Fail closed if any Python interpreter, bytecode, source, or Node binary exists in bundle_dir."""
    root = bundle_dir.resolve()
    if not root.is_dir():
        raise RuntimeError(f"native bundle directory does not exist: {root}")
    violations: list[str] = []
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        lower_name = path.name.lower()
        if path.suffix.lower() in FORBIDDEN_PYTHON_SUFFIXES:
            violations.append(f"python artifact: {rel}")
            continue
        if rel.startswith("deepseek_infra/"):
            violations.append(f"legacy python package: {rel}")
            continue
        if any(lower_name.startswith(prefix) for prefix in FORBIDDEN_RUNTIME_PREFIXES):
            violations.append(f"forbidden runtime binary: {rel}")
    if violations:
        raise RuntimeError("zero-Python native bundle check failed: " + "; ".join(violations[:10]))


def resolve_native_binary(
    stem: str,
    search_dirs: list[Path],
    *,
    windows: bool | None = None,
) -> Path | None:
    name = executable_name(stem, windows=windows)
    for directory in search_dirs:
        candidate = directory / name
        if candidate.is_file():
            return candidate
    return None


def default_native_search_dirs(root: Path) -> list[Path]:
    return [
        root / "bin",
        root / "go" / "bin",
        root / "rust" / "target" / "release",
        root / "rust" / "target" / "debug",
    ]


def build_native_bundle(
    *,
    root: Path = PROJECT_ROOT,
    output_dir: Path | None = None,
    name: str = APP_NAME,
    binaries_dir: Path | None = None,
    skip_frontend_build: bool = False,
    clean: bool = False,
    windows: bool | None = None,
) -> Path:
    """Stage a self-contained native Go+Rust bundle and enforce zero-Python invariants."""
    root = root.resolve()
    dist_root = (output_dir or (root / "dist")).resolve()
    bundle_dir = dist_root / name
    static_dir = root / "static"

    if clean and bundle_dir.exists():
        shutil.rmtree(bundle_dir)

    if not skip_frontend_build:
        frontend_script = root / "scripts" / "build_frontend.py"
        frontend_result = subprocess.call([sys.executable, str(frontend_script)], cwd=str(root))
        if frontend_result != 0:
            raise RuntimeError(f"frontend build failed with exit code {frontend_result}")
    if not (static_dir / "ui" / "index.html").is_file():
        raise RuntimeError("Cannot build native bundle: static/ui/index.html is missing")

    search_dirs = ([binaries_dir.resolve()] if binaries_dir is not None else []) + default_native_search_dirs(root)
    missing: list[str] = []
    resolved: dict[str, Path] = {}
    for stem in NATIVE_REQUIRED_BINARIES:
        found = resolve_native_binary(stem, search_dirs, windows=windows)
        if found is None:
            missing.append(executable_name(stem, windows=windows))
        else:
            resolved[stem] = found
    if missing:
        raise RuntimeError(
            "Missing compiled Go/Rust native binaries for zero-Python bundle: "
            + ", ".join(missing)
            + ". Pass --binaries-dir <dir> or build via CI."
        )

    for stem in NATIVE_OPTIONAL_HELPERS:
        found = resolve_native_binary(stem, search_dirs, windows=windows)
        if found is not None:
            resolved[stem] = found

    bundle_dir.mkdir(parents=True, exist_ok=True)
    bin_out = bundle_dir / "bin"
    bin_out.mkdir(parents=True, exist_ok=True)
    for stem, src in resolved.items():
        dst = bin_out / executable_name(stem, windows=windows)
        shutil.copy2(src, dst)
        if os.name != "nt":
            dst.chmod(0o755)

    for folder_name in ("static", "skills"):
        src_dir = root / folder_name
        if src_dir.is_dir():
            shutil.copytree(src_dir, bundle_dir / folder_name, dirs_exist_ok=True)
    golden_skills = root / "evals" / "golden" / "skills"
    if golden_skills.is_dir():
        shutil.copytree(golden_skills, bundle_dir / "evals" / "golden" / "skills", dirs_exist_ok=True)
    version_file = root / "VERSION"
    if version_file.is_file():
        shutil.copy2(version_file, bundle_dir / "VERSION")

    verify_zero_python_bundle(bundle_dir)

    if name == APP_NAME:
        legacy_dir = dist_root / LEGACY_NAME
        if clean and legacy_dir.exists():
            shutil.rmtree(legacy_dir)
        shutil.copytree(bundle_dir, legacy_dir, dirs_exist_ok=True)
        verify_zero_python_bundle(legacy_dir)

    return bundle_dir


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--clean",
        action="store_true",
        help="Remove previous output directory before staging.",
    )
    parser.add_argument(
        "--name",
        default=APP_NAME,
        help="Name of the staged bundle (default: %(default)s).",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=PROJECT_ROOT / "dist",
        help="Destination directory for the bundle (default: dist/).",
    )
    parser.add_argument(
        "--binaries-dir",
        type=Path,
        default=None,
        help="Directory containing compiled Go/Rust native executables.",
    )
    parser.add_argument(
        "--skip-frontend-build",
        action="store_true",
        help="Use prebuilt static/ui/index.html without running build_frontend.py.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        bundle_dir = build_native_bundle(
            root=PROJECT_ROOT,
            output_dir=args.output_dir,
            name=args.name,
            binaries_dir=args.binaries_dir,
            skip_frontend_build=args.skip_frontend_build,
            clean=args.clean,
        )
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    print(f"Native zero-Python bundle staged at: {bundle_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

"""Run an offline compatibility witness against the released Python source."""

from __future__ import annotations

import argparse
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parents[1]
ARCHIVE_COMMIT = "ebd3b5be296cc03719e2e28da290c56c6242f5e1"
HOST_ENV = frozenset({"PATH", "SYSTEMROOT", "TEMP", "TMP", "TZ", "WINDIR"})
FIXTURE_ENV = frozenset({
    "AUTH_TOKEN", "DEEPSEEK_BACKUP_CRYPTO_HELPER", "DEEPSEEK_RUNTIME_MODE", "STATELESS_MCP_BACKUP_URL",
})



def archived_file_bytes(relative: str) -> bytes:
    """Read exact bytes for a historical fixture's original source."""
    return subprocess.check_output(["git", "show", f"{ARCHIVE_COMMIT}:{relative}"], cwd=ROOT, timeout=30)


def run_source(
    code: str,
    args: list[str],
    *,
    stdin: str | None = None,
    data_root: Path | None = None,
    fixture_env: dict[str, str] | None = None,
    timeout: float = 120,
) -> subprocess.CompletedProcess[str]:
    files = subprocess.check_output(
        ["git", "archive", "--format=zip", ARCHIVE_COMMIT, "VERSION", "deepseek_infra", "scripts"],
        cwd=ROOT,
        timeout=30,
    )
    with tempfile.TemporaryDirectory(prefix="deepseek-archived-oracle-") as directory:
        snapshot = Path(directory).resolve()
        with zipfile.ZipFile(io.BytesIO(files)) as archive:
            for entry in archive.infolist():
                target = (snapshot / entry.filename).resolve()
                if not target.is_relative_to(snapshot) or stat.S_ISLNK(entry.external_attr >> 16):
                    raise ValueError(f"unsafe archive entry: {entry.filename}")
            archive.extractall(snapshot)
        inherited = {name: value for name, value in os.environ.items() if name.upper() in HOST_ENV}
        inherited.update({name: value for name, value in (fixture_env or {}).items() if name in FIXTURE_ENV})
        root = data_root.resolve() if data_root is not None else snapshot
        if root == ROOT or root in ROOT.parents or root.is_relative_to(ROOT):
            raise ValueError("archived oracle requires an isolated data root")
        inherited["DEEPSEEK_INFRA_ROOT"] = str(root)
        bootstrap = "import os, sys; sys.path.insert(0, os.getcwd())\n"
        return subprocess.run(
            [sys.executable, "-I", "-X", "utf8", "-c", bootstrap + code, *args],
            cwd=snapshot,
            env=inherited,
            capture_output=True,
            input=stdin,
            text=True,
            encoding="utf-8",
            check=False,
            timeout=timeout,
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stdin", action="store_true", help="forward redirected UTF-8 fixture input")
    parser.add_argument("code")
    parser.add_argument("args", nargs=argparse.REMAINDER)
    options = parser.parse_args(argv)
    input_text = sys.stdin.buffer.read().decode("utf-8") if options.stdin else None
    data_root = os.environ.get("DEEPSEEK_INFRA_ROOT")
    result = run_source(
        options.code, options.args, stdin=input_text,
        data_root=Path(data_root) if data_root else None,
        fixture_env=dict(os.environ),
    )
    sys.stdout.buffer.write(result.stdout.encode("utf-8"))
    sys.stderr.buffer.write(result.stderr.encode("utf-8"))
    return result.returncode


def workspace_json(code: str, args: list[str], *, data_root: Path | None = None) -> object:
    result = run_source(code, args, data_root=data_root)
    if result.returncode:
        raise RuntimeError(f"archived workspace fixture failed: {result.stderr.strip()}")
    return json.loads(result.stdout)


if __name__ == "__main__":
    raise SystemExit(main())

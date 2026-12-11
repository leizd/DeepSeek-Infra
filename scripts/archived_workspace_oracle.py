"""Run an offline compatibility witness against the released Python source."""

from __future__ import annotations

import argparse
import atexit
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import zipfile
from collections.abc import Iterator
from contextlib import ExitStack, contextmanager
from functools import cache


ROOT = Path(__file__).resolve().parents[1]
ARCHIVE_COMMIT = "ebd3b5be296cc03719e2e28da290c56c6242f5e1"
WAVE2_COMMIT = "dcd5ebb832c292826de83fdc49228e1b3ee66085"
HOST_ENV = frozenset({"PATH", "SYSTEMROOT", "TEMP", "TMP", "TZ", "WINDIR"})
FIXTURE_ENV = frozenset({
    "AUTH_TOKEN", "DEEPSEEK_BACKUP_CRYPTO_HELPER", "DEEPSEEK_RUNTIME_MODE", "STATELESS_MCP_BACKUP_URL",
    "DEEPSEEK_GO_CONTROL", "HOME_LIMIT_MISSING", "HOME_LIMIT_RAW", "TRACE_ENABLED",
    "DEEPSEEK_RUST_GATEWAY", "DEEPSEEK_RUST_GATEWAY_URL", "DEEPSEEK_RUST_MCP", "DEEPSEEK_RUST_POLICY", "DEEPSEEK_RUST_RAG",
    "EDGE_ALLOW_MODEL_PATH_OVERRIDE", "EDGE_INFERENCE_ENABLED", "EDGE_INFERENCE_PROVIDER", "EDGE_MAX_TOKENS",
    "EDGE_MODE", "EDGE_MODEL_NAME", "EDGE_MODEL_PATH", "EDGE_N_CTX", "EDGE_N_GPU_LAYERS", "EDGE_N_THREADS",
    "EDGE_PROVIDER", "EDGE_TEMPERATURE", "EDGE_TOP_P",
    "MCP_CAPABILITY", "MCP_CLIENT_CIRCUIT_BREAKER_FAILURES", "MCP_CLIENT_CIRCUIT_BREAKER_RESET_SECONDS",
    "MCP_CLIENT_ENABLED", "MCP_CLIENT_MAX_RETRIES", "MCP_CLIENT_RETRY_BACKOFF_SECONDS", "MCP_CLIENT_SERVERS",
    "MCP_CLIENT_TIMEOUT_SECONDS", "MCP_ENABLED", "MCP_EXPOSE_PROMPTS", "MCP_EXPOSE_RESOURCES", "MCP_PROTOCOL_VERSION",
    "SCHEDULER_DLQ_ENABLED", "SCHEDULER_ENABLED", "SCHEDULER_MAX_CONCURRENCY", "SCHEDULER_MAX_QUEUE_DEPTH",
    "SCHEDULER_ORPHAN_SECONDS", "SCHEDULER_RATE_BURST", "SCHEDULER_RATE_PER_SECOND",
})



def archived_file_bytes(relative: str) -> bytes:
    """Read exact bytes for a historical fixture's original source."""
    return subprocess.check_output(["git", "show", f"{ARCHIVE_COMMIT}:{relative}"], cwd=ROOT, timeout=30)


def extract_tracked_paths(revision: str, snapshot: Path, *paths: str) -> None:
    files = subprocess.check_output(
        ["git", "archive", "--format=zip", revision, *paths],
        cwd=ROOT,
        timeout=45,
    )
    with zipfile.ZipFile(io.BytesIO(files)) as archive:
        for entry in archive.infolist():
            target = (snapshot / entry.filename).resolve()
            if not target.is_relative_to(snapshot) or stat.S_ISLNK(entry.external_attr >> 16):
                raise ValueError(f"unsafe archive entry: {entry.filename}")
        archive.extractall(snapshot)


@contextmanager
def archived_checkout(revision: str, *paths: str) -> Iterator[Path]:
    """Materialize named paths from an immutable oracle revision in a temporary directory."""
    if revision not in (ARCHIVE_COMMIT, WAVE2_COMMIT):
        raise ValueError("unrecognized historical oracle revision")
    with tempfile.TemporaryDirectory(prefix="deepseek-archived-oracle-") as directory:
        snapshot = Path(directory).resolve()
        extract_tracked_paths(revision, snapshot, *paths)
        yield snapshot


_SOURCE_CHECKOUTS = ExitStack()
atexit.register(_SOURCE_CHECKOUTS.close)


@cache
def _source_checkout(revision: str) -> Path:
    return _SOURCE_CHECKOUTS.enter_context(archived_checkout(revision, "VERSION", "deepseek_infra", "scripts"))


def run_source(
    code: str,
    args: list[str],
    *,
    stdin: str | None = None,
    data_root: Path | None = None,
    fixture_env: dict[str, str] | None = None,
    timeout: float = 120,
    revision: str = ARCHIVE_COMMIT,
) -> subprocess.CompletedProcess[str]:
    snapshot = _source_checkout(revision)
    with tempfile.TemporaryDirectory(prefix="deepseek-oracle-data-") as directory:
        inherited = {name: value for name, value in os.environ.items() if name.upper() in HOST_ENV}
        inherited.update({name: value for name, value in (fixture_env or {}).items() if name in FIXTURE_ENV})
        root = data_root.resolve() if data_root is not None else Path(directory).resolve()
        if root == ROOT or root in ROOT.parents or root.is_relative_to(ROOT):
            raise ValueError("archived oracle requires an isolated data root")
        inherited["DEEPSEEK_INFRA_ROOT"] = str(root)
        fixture_home = (fixture_env or {}).get("DEEPSEEK_ORACLE_TEST_HOME")
        if fixture_home:
            home = Path(fixture_home).resolve(strict=True)
            if home == ROOT or home in ROOT.parents or home.is_relative_to(ROOT):
                raise ValueError("archived oracle requires an isolated fixture home")
            inherited["HOME"] = str(home)
            if os.name == "nt":
                inherited["USERPROFILE"] = str(home)
        bootstrap = "import os, sys; sys.path.insert(0, os.getcwd())\n"
        fixture_modules = (fixture_env or {}).get("DEEPSEEK_ORACLE_TEST_MODULES")
        if fixture_modules:
            modules = Path(fixture_modules).resolve(strict=True)
            if not modules.is_relative_to(root):
                raise ValueError("archived oracle module fixtures must be under the test data root")
            bootstrap += f"sys.path.insert(1, {str(modules)!r})\n"
        return subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", "-c", bootstrap + code, *args],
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
    parser.add_argument("--wave2", action="store_true", help="use the frozen Wave 2 Python reference")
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
        revision=WAVE2_COMMIT if options.wave2 else ARCHIVE_COMMIT,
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

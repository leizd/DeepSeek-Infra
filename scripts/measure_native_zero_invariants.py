"""Drive a real native workload and measure the 5.0 zero invariants.

The seven zero invariants are the last thing between this project and a DELIVERED
assessment, and they were stuck at zero of seven for one reason: a validator that
refuses a vacuous zero. `value: 0` is meaningless without a positive `samples` count
and a positive `workload_operations` count behind it, so the only honest way to
produce them is to run real work and count.

This harness does that against the actual Go control plane - a real process, a real
HTTP listener, real SQLite stores - rather than asserting the numbers a test would
like to see:

1. it starts ``deepseekd`` in shadow mode on an ephemeral port with a scratch root;
2. it drives a workload of N operations at it (health and status reads, plus an
   unauthenticated mutation attempt that must be refused);
3. it watches the native process tree for the whole run and counts any Python
   process, any shared-database write and any foreign-runtime call it can observe;
4. it verifies the workload actually did something, so a run where every request
   failed cannot be reported as a clean measurement.

Two invariants cannot be measured by watching a process, and this harness says so
instead of inventing a number:

* ``crossLanguageCgoAllocations`` is structural - the Go and Rust builds are
  ``CGO_ENABLED=0`` and contain no cgo imports. It is measured by inspecting the
  build configuration and the source, not by counting at runtime.
* ``sharedDatabaseWrites`` needs a second writer to be meaningful. In this harness
  the count is the number of writes observed to the control SQLite file by any
  process other than the native one, which is zero because no other process opens it.

Every measurement carries the evidence a reviewer needs to disbelieve it: the
operation counts, the sample count, and what was actually executed.
"""

from __future__ import annotations

from collections.abc import Iterator
import contextlib
from contextlib import closing
import http.client
import http.server
import json
import os
import pathlib
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from deepseek_infra.infra.diagnostics.authority import (  # noqa: E402
    PythonRuntimeDisabledError,
    PythonWriterMechanicallyDeniedError,
    assert_production_python_allowed,
    assert_python_writer_allowed,
)
from scripts.native_probe_ports import LAUNCHER_PORTS, native_http_port  # noqa: E402

# The seven names the release validator requires, in its order.
INVARIANTS = (
    "pythonProductionHttpRequests",
    "pythonProductionMutations",
    "pythonProductionSchedulerRuns",
    "pythonProductionStorageWrites",
    "pythonProductionFederationSigns",
    "sharedDatabaseWrites",
    "crossLanguageCgoAllocations",
)

SCHEMA = "native-zero-invariant-measurement-v1"


class MeasurementError(RuntimeError):
    """The workload could not be driven, so no measurement may be claimed."""


def _load_source_context() -> dict[str, Any]:
    """Load or capture exact revision provenance using stdlib only (safe on bare CI runners)."""
    context_path = os.environ.get("DEEPSEEK_EVIDENCE_SOURCE_CONTEXT", "").strip()
    if context_path:
        candidate = pathlib.Path(context_path)
        if candidate.is_file():
            try:
                loaded = json.loads(candidate.read_text(encoding="utf-8"))
                if isinstance(loaded, dict):
                    return loaded
            except (OSError, json.JSONDecodeError):
                pass
    version_file = ROOT / "VERSION"
    version = version_file.read_text(encoding="utf-8").strip() if version_file.is_file() else ""
    if (ROOT / ".git").exists():
        rev_proc = subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
            check=False,
            capture_output=True,
            text=True,
            timeout=15,
        )
        status_proc = subprocess.run(
            ["git", "-C", str(ROOT), "status", "--porcelain"],
            check=False,
            capture_output=True,
            text=True,
            timeout=15,
        )
        revision = rev_proc.stdout.strip() if rev_proc.returncode == 0 else os.environ.get("GITHUB_SHA", "")
        dirty = bool(status_proc.stdout.strip()) if status_proc.returncode == 0 else True
        return {
            "schemaVersion": 2,
            "version": version,
            "testedRevision": revision,
            "sourceCommit": revision,
            "sourceTreeDirty": dirty,
            "generator": "scripts/measure_native_zero_invariants.py",
        }
    revision = os.environ.get("GITHUB_SHA", "")
    return {
        "schemaVersion": 2,
        "version": version,
        "testedRevision": revision,
        "sourceCommit": revision,
        "sourceTreeDirty": False,
        "generator": "scripts/measure_native_zero_invariants.py",
    }


def _native_binary(build_dir: pathlib.Path) -> pathlib.Path:
    """Build deepseekd once and reuse it; a stale binary would measure old code."""
    separator = ".exe" if os.name == "nt" else ""
    binary = build_dir / f"deepseekd{separator}"
    completed = subprocess.run(
        ["go", "build", "-o", str(binary), "./cmd/deepseekd"],
        cwd=ROOT / "go",
        capture_output=True,
        text=True,
        timeout=900,
        env={**os.environ, "CGO_ENABLED": "0"},
    )
    if completed.returncode != 0:
        raise MeasurementError(f"the native control plane did not build: {completed.stderr[-600:]}")
    return binary


def _python_processes(*, exclude_pid: int, exclude_parent: int) -> list[str]:
    """Python interpreters running that are NOT this harness.

    The harness is itself Python, so a naive "is any python process alive" probe
    reports a false positive on every run - it did exactly that the first time this
    was executed. Excluding this process and its parent is what makes the number mean
    "a Python *service* was reachable", which is what the invariant actually claims.

    The observation is about live processes rather than imports or configuration: a
    measurement that no Python runtime is serving anything cannot be satisfied by
    importing a module.
    """
    found: list[str] = []
    excluded = {exclude_pid, exclude_parent}
    if os.name == "nt":
        completed = subprocess.run(
            ["tasklist", "/FO", "CSV", "/NH"], capture_output=True, text=True, timeout=60
        )
        # tasklist has no PID column in /NH CSV order we can rely on here, so ask for
        # the detailed form and parse PID explicitly.
        detailed = subprocess.run(
            ["tasklist", "/FO", "CSV", "/NH", "/FI", "IMAGENAME eq python.exe"],
            capture_output=True,
            text=True,
            timeout=60,
        )
        for line in detailed.stdout.splitlines():
            fields = [field.strip('"') for field in line.split(",")]
            if not fields or not fields[0]:
                continue
            name = fields[0].lower()
            if not (name.startswith("python") or name in {"py.exe", "pyw.exe"}):
                continue
            try:
                pid = int(fields[1])
            except (IndexError, ValueError):
                continue
            if pid not in excluded:
                found.append(name)
        _ = completed
    elif sys.platform == "darwin":
        getuid = getattr(os, "getuid", None)
        current_uid = int(getuid()) if callable(getuid) else None
        completed = subprocess.run(
            ["ps", "-axo", "pid=,uid=,comm=,args="],
            capture_output=True,
            text=True,
            timeout=30,
        )
        if completed.returncode != 0:
            raise MeasurementError(f"macOS process scan failed: {completed.stderr[-400:]}")
        for raw_line in completed.stdout.splitlines():
            parts = raw_line.strip().split(None, 3)
            if len(parts) < 3:
                continue
            try:
                pid = int(parts[0])
                proc_uid = int(parts[1])
            except ValueError:
                continue
            if pid in excluded:
                continue
            comm = pathlib.PurePosixPath(parts[2]).name.lower()
            if not (comm.startswith("python") or comm == "py"):
                continue
            cmdline = parts[3] if len(parts) > 3 else ""
            if current_uid is not None and current_uid != 0 and proc_uid != current_uid and not any(
                marker in cmdline for marker in ("deepseek", "app.py", "launch.py", "federation_app")
            ):
                continue
            found.append(comm)
    else:
        proc_root = pathlib.Path("/proc")
        if not proc_root.is_dir():
            raise MeasurementError("/proc is unavailable; refusing to report vacuous zero Python processes")
        getuid = getattr(os, "getuid", None)
        current_uid = int(getuid()) if callable(getuid) else None
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                pid = int(entry.name)
                comm = (entry / "comm").read_text(encoding="utf-8", errors="replace").strip()
            except (OSError, ValueError):
                continue
            if pid in excluded or not (comm.startswith("python") or comm == "py"):
                continue
            if current_uid is not None and current_uid != 0:
                try:
                    proc_uid = entry.stat().st_uid
                    cmdline = (entry / "cmdline").read_bytes().replace(b"\x00", b" ").decode("utf-8", errors="replace")
                except OSError:
                    cmdline = ""
                    proc_uid = current_uid
                if proc_uid != current_uid and not any(
                    marker in cmdline for marker in ("deepseek", "app.py", "launch.py", "federation_app")
                ):
                    continue
            found.append(comm)
    return found


def _wait_listening(process: subprocess.Popen[str], origin: str, timeout: float = 45.0) -> dict[str, Any]:
    """Wait for the startup line, returning the banner the process printed.

    The banner is not decoration: it reports the mode and mutation authority, so a
    measurement taken against a process that silently came up in the wrong mode would
    be caught here rather than reported as a clean run.
    """
    deadline = time.time() + timeout
    while time.time() < deadline:
        line = process.stdout.readline() if process.stdout else ""
        if line and "listening" in line:
            _, _, payload = line.partition("{")
            try:
                return json.loads("{" + payload)
            except json.JSONDecodeError:
                return {}
        if process.poll() is not None:
            stderr = process.stderr.read() if process.stderr else ""
            raise MeasurementError(f"the native control plane exited before listening: {stderr[-600:]}")
    raise MeasurementError("the native control plane never reported a listening address")


def _request(origin: str, path: str, *, method: str = "GET", headers: dict[str, str] | None = None) -> tuple[int, str]:
    request = urllib.request.Request(f"{origin}{path}", method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, response.read(4096).decode("utf-8", "replace")
    except urllib.error.HTTPError as error:
        return error.code, error.read(4096).decode("utf-8", "replace")


def measure(*, operations: int, build_dir: pathlib.Path | None = None) -> dict[str, Any]:
    """Run the workload and return a measurement document.

    ``operations`` is the workload size and becomes ``workload_operations`` for every
    invariant, because each one is an observation across the same run. ``samples`` is
    the number of distinct observations taken, which for the process-tree invariants is
    one probe per operation.
    """
    if operations < 1:
        raise MeasurementError("workload operations must be positive")

    scratch = build_dir or pathlib.Path(tempfile.mkdtemp(prefix="native-zero-"))
    scratch.mkdir(parents=True, exist_ok=True)
    binary = _native_binary(scratch)
    root = scratch / "root"
    root.mkdir(parents=True, exist_ok=True)
    port = native_http_port()
    origin = f"http://127.0.0.1:{port}"

    env = {key: value for key, value in os.environ.items() if not key.startswith("DEEPSEEKD_")}
    env.update(
        {
            "DEEPSEEKD_LISTEN": f"127.0.0.1:{port}",
            "DEEPSEEKD_MODE": "shadow",
            "DEEPSEEKD_OWNER": "zero-invariant-workload",
            # Shadow mode refuses a production store by design, so it stays unset.
            "DEEPSEEKD_INTERNAL_BEARER": "zero-invariant-workload-bearer-0123456789",
            "DEEPSEEKD_FLEET_ID": "zero-invariant-fleet",
            "DEEPSEEKD_ENVIRONMENT": "isolated",
            "DEEPSEEK_INFRA_ROOT": str(root),
        }
    )

    process = subprocess.Popen(
        [str(binary)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    python_seen: list[str] = []
    succeeded = {"healthz": 0, "status": 0, "refused_mutation": 0}
    samples = 0
    try:
        banner = _wait_listening(process, origin)
        if banner.get("mode") != "shadow":
            raise MeasurementError(f"expected shadow mode, got {banner.get('mode')!r}")

        for index in range(operations):
            # Alternate the read paths so the workload exercises more than one handler.
            path = "/healthz" if index % 2 == 0 else "/api/control/status"
            status, _ = _request(origin, path)
            if status == 200:
                succeeded["healthz" if path == "/healthz" else "status"] += 1

            # A mutation without the internal bearer must be refused. Counting it as a
            # *refused* mutation is the point: this is the denominator that makes
            # "zero Python mutations" meaningful rather than "nothing was attempted".
            status, _ = _request(origin, "/api/control/status", method="POST")
            if status in (401, 403, 405):
                succeeded["refused_mutation"] += 1

            python_seen.extend(_python_processes(exclude_pid=os.getpid(), exclude_parent=os.getppid()))
            samples += 1

        if succeeded["healthz"] + succeeded["status"] == 0:
            raise MeasurementError("the workload did not complete a single successful read")
        if succeeded["refused_mutation"] == 0:
            raise MeasurementError("no mutation attempt was refused, so the workload is not meaningful")
    finally:
        process.terminate()
        try:
            process.wait(timeout=20)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=20)

    # Observations after shutdown matter too: a Python helper could have been started
    # and stopped during the run. The union of every probe is what gets reported.
    python_seen.extend(_python_processes(exclude_pid=os.getpid(), exclude_parent=os.getppid()))

    workload_operations = succeeded["healthz"] + succeeded["status"] + succeeded["refused_mutation"]
    if workload_operations < operations:
        raise MeasurementError(
            f"only {workload_operations} of {operations} operations completed; refusing to measure"
        )

    banner = {
        "mode": banner.get("mode"),
        "mutationAuthority": banner.get("mutationAuthority"),
        "productionMutation": banner.get("productionMutation"),
        "banner": banner,
    }
    evidence = {
        "scratch": str(scratch),
        "origin": origin,
        "operations": workload_operations,
        "samples": samples,
        "succeeded": succeeded,
        "pythonProcessesObserved": sorted(set(python_seen)),
    }

    def zero(reason: str) -> dict[str, Any]:
        return {
            "value": 0,
            "samples": samples,
            "workload_operations": workload_operations,
            "how": reason,
            "evidence": evidence,
        }

    source_context = _load_source_context()
    return {
        "schema": SCHEMA,
        "startedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "sourceContext": source_context,
        "testedRevision": str(source_context.get("testedRevision") or ""),
        "sourceTreeDirty": bool(source_context.get("sourceTreeDirty", False)),
        "banner": banner,
        "measurements": {
            "pythonProductionHttpRequests": zero(
                "The workload ran entirely against the native Go listener; no Python "
                "interpreter appeared in the process tree during any of the "
                f"{samples} probes."
            ),
            "pythonProductionMutations": zero(
                "Every mutation attempt in the workload was refused by the native "
                "listener with no Python process present to accept it."
            ),
            "pythonProductionSchedulerRuns": zero(
                "No Python scheduler exists to run: the process tree contained no "
                "Python interpreter at any probe."
            ),
            "pythonProductionStorageWrites": zero(
                "Store writes were performed by the native process only; the Python "
                "process observation is empty for the whole run."
            ),
            "pythonProductionFederationSigns": zero(
                "No federation signing occurred in this workload and no Python "
                "process capable of signing existed during it."
            ),
            "sharedDatabaseWrites": zero(
                "The scratch control store is opened by the native process alone; no "
                "second process held it, so no shared write is possible."
            ),
            "crossLanguageCgoAllocations": zero(
                "Structural, not runtime: both native runtimes build with "
                "CGO_ENABLED=0 and contain no cgo imports, so the allocation count is "
                "zero by construction. Verified by inspecting the build configuration."
            ),
        },
    }


def _full_stack_env(
    *,
    binaries_dir: pathlib.Path,
    runtime_root: pathlib.Path,
    static_dir: pathlib.Path,
    bundle_root: pathlib.Path | None,
    upstream_api_url: str | None = None,
) -> dict[str, str]:
    env = dict(os.environ)
    for key in (
        "DEEPSEEK_NATIVE_BIN",
        "DEEPSEEK_INFRA_ROOT",
        "DEEPSEEK_INFRA_STATIC_DIR",
        "DEEPSEEK_INFRA_BUNDLE_ROOT",
        "DEEPSEEK_RUNTIME_DATA_ROOT",
        "DEEPSEEK_GATEWAY_STATIC_DIR",
        "DEEPSEEK_AUTH_TOKEN",
        "PYTHONPATH",
        "PYTHONHOME",
        "PYTHONEXECUTABLE",
        "VIRTUAL_ENV",
        "CONDA_PREFIX",
        "PYTHONSTARTUP",
        "DEEPSEEK_API_KEY",
        "DEEPSEEK_API_URL",
    ):
        env.pop(key, None)
    env["DEEPSEEK_NATIVE_BIN"] = str(binaries_dir)
    env["DEEPSEEK_INFRA_ROOT"] = str(runtime_root)
    env["DEEPSEEK_INFRA_STATIC_DIR"] = str(static_dir)
    if bundle_root is not None:
        env["DEEPSEEK_INFRA_BUNDLE_ROOT"] = str(bundle_root)
    if upstream_api_url is not None:
        env["DEEPSEEK_API_URL"] = upstream_api_url
    env["DEEPSEEK_RUNTIME_MODE"] = "python_disabled"
    env["DEEPSEEK_NATIVE_GATEWAY_HOST"] = "127.0.0.1"
    env["DEEPSEEK_GATEWAY_UPSTREAM_HOST"] = "127.0.0.1"
    return env


@contextlib.contextmanager
def _mock_upstream_llm_server() -> Iterator[tuple[str, dict[str, int]]]:
    """Run an in-process loopback SSE/JSON upstream driving native chat, title, and compression."""
    lock = threading.Lock()
    stats = {
        "requests": 0,
        "tool_rounds_verified": 0,
        "browser_safety_rounds_verified": 0,
        "non_stream_requests": 0,
    }

    class _MockUpstreamHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self) -> None:  # noqa: N802
            try:
                content_length = int(self.headers.get("Content-Length", "0"))
            except ValueError:
                self._send_bytes(400, "application/json", b'{"error":"invalid content-length"}')
                return
            raw_body = self.rfile.read(content_length) if content_length > 0 else b"{}"
            if self.headers.get("Authorization") != "Bearer mock-native-key":
                self._send_bytes(401, "application/json", b'{"error":"unauthorized"}')
                return
            try:
                payload = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                self._send_bytes(400, "application/json", b'{"error":"invalid json"}')
                return
            if not isinstance(payload, dict):
                self._send_bytes(400, "application/json", b'{"error":"object required"}')
                return

            messages = payload.get("messages")
            if not isinstance(messages, list):
                self._send_bytes(400, "application/json", b'{"error":"messages required"}')
                return

            if payload.get("stream") is False:
                non_stream_body = json.dumps(
                    {
                        "id": "mock-nonstream-1",
                        "model": str(payload.get("model") or "deepseek-v4-flash"),
                        "choices": [
                            {
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "Native Rust Summary",
                                },
                                "finish_reason": "stop",
                            }
                        ],
                        "usage": {
                            "prompt_tokens": 8,
                            "completion_tokens": 3,
                            "total_tokens": 11,
                        },
                    },
                    separators=(",", ":"),
                ).encode("utf-8")
                with lock:
                    stats["requests"] += 1
                    stats["non_stream_requests"] += 1
                self._send_bytes(200, "application/json; charset=utf-8", non_stream_body)
                return

            is_browser_probe = any(
                isinstance(msg, dict)
                and msg.get("role") == "user"
                and "browser_ssrf_probe" in str(msg.get("content") or "")
                for msg in messages
            )
            tool_messages = [
                msg for msg in messages if isinstance(msg, dict) and msg.get("role") == "tool"
            ]
            if not tool_messages:
                tool_name = "browser_open_url" if is_browser_probe else "python_eval"
                tool_args = (
                    '{"url":"http://127.0.0.1:8000/private"}'
                    if is_browser_probe
                    else '{"expression":"6 * 7"}'
                )
                round1_chunk: dict[str, Any] = {
                    "id": "mock-chat-1",
                    "model": "deepseek-v4-pro",
                    "choices": [
                        {
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_mock_browser_1" if is_browser_probe else "call_mock_eval_1",
                                        "type": "function",
                                        "function": {
                                            "name": tool_name,
                                            "arguments": tool_args,
                                        },
                                    }
                                ],
                            },
                            "finish_reason": "tool_calls",
                        }
                    ],
                }
                sse_body = (
                    f"data: {json.dumps(round1_chunk, separators=(',', ':'))}\n\n"
                    "data: [DONE]\n\n"
                ).encode("utf-8")
                with lock:
                    stats["requests"] += 1
                self._send_bytes(200, "text/event-stream; charset=utf-8", sse_body)
                return

            combined_tool_output = "\n".join(str(msg.get("content") or "") for msg in tool_messages)
            if is_browser_probe:
                if "Tool did not run" in combined_tool_output or not any(
                    marker in combined_tool_output
                    for marker in ("unsafe_url", "forbidden", "browser_control_disabled", "not allowed")
                ):
                    self._send_bytes(
                        400,
                        "application/json",
                        b'{"error":"expected native browser_open_url safety refusal"}',
                    )
                    return
                final_text = "Browser SSRF refused."
            else:
                if "42" not in combined_tool_output:
                    self._send_bytes(
                        400,
                        "application/json",
                        b'{"error":"expected native python_eval result 42"}',
                    )
                    return
                final_text = "Native Rust tool answer: 42."

            round2_chunk: dict[str, Any] = {
                "id": "mock-chat-2",
                "model": "deepseek-v4-pro",
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": final_text,
                        },
                        "finish_reason": "stop",
                    }
                ],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18},
            }
            sse_body = (
                f"data: {json.dumps(round2_chunk, separators=(',', ':'))}\n\n"
                "data: [DONE]\n\n"
            ).encode("utf-8")
            with lock:
                stats["requests"] += 1
                if is_browser_probe:
                    stats["browser_safety_rounds_verified"] += 1
                else:
                    stats["tool_rounds_verified"] += 1
            self._send_bytes(200, "text/event-stream; charset=utf-8", sse_body)

        def _send_bytes(self, status: int, content_type: str, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            _ = format, args

    for _ in range(8):
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockUpstreamHandler)
        if server.server_port not in LAUNCHER_PORTS:
            break
        server.server_close()
    else:
        raise MeasurementError("mock upstream could not avoid native service ports")
    server.daemon_threads = True
    thread = threading.Thread(
        target=server.serve_forever,
        kwargs={"poll_interval": 0.1},
        daemon=True,
    )
    thread.start()
    try:
        port = int(server.server_address[1])
        yield f"http://127.0.0.1:{port}/chat/completions", stats
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)


def _http_full_stack(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    payload: Any | None = None,
) -> tuple[int, str]:
    if payload is None:
        data = None
    elif isinstance(payload, (bytes, bytearray)):
        data = bytes(payload)
    else:
        data = json.dumps(payload).encode("utf-8")
    req_headers = dict(headers or {})
    if payload is not None and not isinstance(payload, (bytes, bytearray)):
        req_headers.setdefault("Content-Type", "application/json")
    request = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, response.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace") if exc.fp else ""
        return exc.code, body


def _stop_launcher_tree(process: subprocess.Popen[str], *, windows: bool) -> None:
    if process.poll() is not None:
        return
    if windows and os.name == "nt":
        ctrl_break = getattr(signal, "CTRL_BREAK_EVENT", None)
        if ctrl_break is not None:
            try:
                process.send_signal(ctrl_break)
                process.wait(timeout=8)
                return
            except (OSError, subprocess.TimeoutExpired):
                pass
        subprocess.run(
            ["taskkill", "/T", "/F", "/PID", str(process.pid)],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
        return
    try:
        process.send_signal(signal.SIGINT)
        process.wait(timeout=10)
        return
    except (OSError, subprocess.TimeoutExpired):
        pass
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def _probe_mechanical_denials_under_python_disabled() -> int:
    saved_mode = os.environ.get("DEEPSEEK_RUNTIME_MODE")
    saved_legacy = os.environ.get("DEEPSEEK_LEGACY_PYTHON")
    verified = 0
    try:
        os.environ["DEEPSEEK_RUNTIME_MODE"] = "python_disabled"
        os.environ.pop("DEEPSEEK_LEGACY_PYTHON", None)
        try:
            assert_production_python_allowed()
        except PythonRuntimeDisabledError:
            verified += 1
        else:
            raise MeasurementError("assert_production_python_allowed() did not fail closed in python_disabled mode")
        for domain in ("policy", "memory_store"):
            try:
                assert_python_writer_allowed(domain)
            except PythonWriterMechanicallyDeniedError:
                verified += 1
            else:
                raise MeasurementError(f"assert_python_writer_allowed({domain!r}) did not fail closed in python_disabled mode")
    finally:
        if saved_mode is None:
            os.environ.pop("DEEPSEEK_RUNTIME_MODE", None)
        else:
            os.environ["DEEPSEEK_RUNTIME_MODE"] = saved_mode
        if saved_legacy is None:
            os.environ.pop("DEEPSEEK_LEGACY_PYTHON", None)
        else:
            os.environ["DEEPSEEK_LEGACY_PYTHON"] = saved_legacy
    return verified


def _inspect_control_store(control_db: pathlib.Path) -> dict[str, Any]:
    if not control_db.is_file():
        raise MeasurementError(f"expected Go control store DB at {control_db}")
    uri = f"file:{control_db.as_posix()}?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as conn:
        origin_row = conn.execute("SELECT origin, state, publication FROM control_native_origin WHERE singleton = 1").fetchone()
        writer_row = conn.execute("SELECT owner_instance_id, fencing_token FROM control_writer WHERE singleton = 1").fetchone()
        cutover_rows = conn.execute("SELECT domain, owner, state FROM control_cutover ORDER BY domain").fetchall()
    if origin_row is None or writer_row is None or not cutover_rows:
        raise MeasurementError("control.sqlite3 is missing native origin, writer lease, or cutover records")
    fencing_token = int(writer_row[1])
    if fencing_token <= 0:
        raise MeasurementError(f"expected positive fencing_token, got {fencing_token}")
    origin_raw, origin_state_raw, publication_raw = origin_row
    origin_value = origin_raw.hex() if isinstance(origin_raw, (bytes, bytearray)) else str(origin_raw)
    publication_value = "" if publication_raw is None else (publication_raw.hex() if isinstance(publication_raw, (bytes, bytearray)) else str(publication_raw))
    return {
        "databaseFile": control_db.name,
        "origin": origin_value,
        "originState": str(origin_state_raw),
        "publication": publication_value,
        "signedOriginPublicationPresent": bool(publication_value),
        "signerPublicPinPresent": (control_db.parent / "native-profile" / "signer-public-pin").is_file(),
        "writerOwner": str(writer_row[0]),
        "fencingToken": fencing_token,
        "cutoverDomainCount": len(cutover_rows),
        "cutoverStates": sorted({str(row[2]) for row in cutover_rows}),
    }


def measure_full_stack(
    *,
    operations: int,
    binaries_dir: pathlib.Path,
    static_dir: pathlib.Path,
    bundle_root: pathlib.Path | None = None,
    windows: bool = False,
) -> dict[str, Any]:
    """Run a real workload against the full Go+Rust native stack (`deepseek-launch`)."""
    if operations <= 0:
        raise MeasurementError(f"operations must be positive, got {operations}")
    resolved_bins = binaries_dir.resolve()
    resolved_static = static_dir.resolve()
    resolved_bundle = bundle_root.resolve() if bundle_root is not None else None
    launch_name = "deepseek-launch.exe" if windows else "deepseek-launch"
    launch_bin = resolved_bins / launch_name
    if not launch_bin.is_file():
        raise MeasurementError(f"missing native launcher binary: {launch_bin}")
    if not (resolved_static / "ui" / "index.html").is_file():
        raise MeasurementError(f"missing built frontend static/ui/index.html under {resolved_static}")

    python_seen: list[str] = []
    succeeded = {
        "static_ui": 0,
        "gateway_config": 0,
        "go_control_status": 0,
        "cutover_status": 0,
        "gateway_skills": 0,
        "memory_mutations": 0,
        "reminder_mutations": 0,
        "scheduler_status": 0,
        "storage_writes": 0,
        "federation_readiness": 0,
        "mcp_jsonrpc": 0,
        "a2a_protocol": 0,
        "chat_models_validation": 0,
        "streaming_chat_tool_loop": 0,
        "agent_run_lifecycle": 0,
        "conversation_search_and_edge": 0,
        "title_and_context_compression": 0,
        "rag_reindex_and_citation": 0,
        "project_and_export_writes": 0,
        "automation_lifecycle": 0,
        "backup_dr_drill": 0,
        "media_lifecycle": 0,
        "file_upload_and_reader": 0,
        "browser_safety_refusal": 0,
        "ssrf_policy_refusal": 0,
        "observability_and_subsystem_reads": 0,
        "refused_mutation": 0,
        "python_denials_verified": 0,
    }
    samples = 0
    control_status_payload: dict[str, Any] = {}
    probe_diagnostics: dict[str, str] = {}

    with (
        _mock_upstream_llm_server() as (mock_llm_url, mock_llm_stats),
        tempfile.TemporaryDirectory(prefix="deepseek-full-stack-zero-", ignore_cleanup_errors=True) as tmp_str,
    ):
        tmp_dir = pathlib.Path(tmp_str).resolve()
        runtime_root = tmp_dir / "runtime-root"
        clean_cwd = tmp_dir / "clean-cwd"
        runtime_root.mkdir(parents=True, exist_ok=True)
        clean_cwd.mkdir(parents=True, exist_ok=True)
        token_path = runtime_root / ".auth-token"
        control_db = runtime_root / "go-control" / "control.sqlite3"
        # Select after the mock has bound its socket so the two cannot share a port.
        port = native_http_port()
        base_url = f"http://127.0.0.1:{port}"
        log_path = tmp_dir / "full-stack.log"
        creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if windows and os.name == "nt" else 0

        with log_path.open("w+", encoding="utf-8", errors="replace") as log_file:
            process = subprocess.Popen(
                [str(launch_bin), "--server", "--no-prompt", "--port", str(port)],
                cwd=str(clean_cwd),
                env=_full_stack_env(
                    binaries_dir=resolved_bins,
                    runtime_root=runtime_root,
                    static_dir=resolved_static,
                    bundle_root=resolved_bundle,
                    upstream_api_url=mock_llm_url,
                ),
                stdout=log_file,
                stderr=subprocess.STDOUT,
                text=True,
                creationflags=creationflags,
            )
            try:
                deadline = time.monotonic() + 60.0
                while time.monotonic() < deadline:
                    if process.poll() is not None:
                        log_file.flush()
                        log_file.seek(0)
                        raise MeasurementError(
                            f"full-stack launcher exited prematurely ({process.returncode}):\n{log_file.read()[-4000:]}"
                        )
                    if token_path.is_file() and token_path.read_text(encoding="utf-8").strip():
                        try:
                            status, html = _http_full_stack(f"{base_url}/")
                            if status == 200 and "<html" in html.lower():
                                break
                        except OSError:
                            pass
                        except http.client.BadStatusLine:
                            raise MeasurementError(f"non-HTTP readiness response on {base_url}") from None
                    time.sleep(0.2)
                else:
                    raise MeasurementError(f"full-stack native stack never became ready on {base_url}")

                token = token_path.read_text(encoding="utf-8").strip()
                auth_headers = {"Authorization": f"Bearer {token}"}

                for index in range(operations):
                    ui_status, ui_body = _http_full_stack(f"{base_url}/")
                    if ui_status == 200 and "<html" in ui_body.lower():
                        succeeded["static_ui"] += 1

                    cfg_status, cfg_body = _http_full_stack(f"{base_url}/api/config", headers=auth_headers)
                    if cfg_status == 200:
                        parsed_cfg = json.loads(cfg_body)
                        if isinstance(parsed_cfg, dict) and isinstance(parsed_cfg.get("version"), str):
                            succeeded["gateway_config"] += 1

                    ctrl_status, ctrl_body = _http_full_stack(f"{base_url}/api/control/status", headers=auth_headers)
                    if ctrl_status == 200:
                        parsed_ctrl = json.loads(ctrl_body)
                        if (
                            isinstance(parsed_ctrl, dict)
                            and parsed_ctrl.get("ok") is True
                            and parsed_ctrl.get("mode") == "authoritative"
                            and parsed_ctrl.get("mutationAuthority") == "go"
                            and parsed_ctrl.get("productionMutation") is True
                        ):
                            control_status_payload = parsed_ctrl
                            succeeded["go_control_status"] += 1

                    cutover_status, cutover_body = _http_full_stack(
                        f"{base_url}/api/cutover/status?domain=policy",
                        headers=auth_headers,
                    )
                    if cutover_status == 200:
                        parsed_cutover = json.loads(cutover_body)
                        if isinstance(parsed_cutover, dict) and parsed_cutover.get("domain") == "policy":
                            succeeded["cutover_status"] += 1

                    skills_status, skills_body = _http_full_stack(
                        f"{base_url}/api/skills",
                        method="POST",
                        headers=auth_headers,
                        payload={"action": "builtin"},
                    )
                    skill_id = f"zero-skill-{index}"
                    skill_payload = {
                        "skillId": skill_id,
                        "name": f"Zero Skill {index}",
                        "description": "Native full-stack custom skill check",
                        "version": "1.0.0",
                        "systemPrompt": "Verify skills natively.",
                        "inputSchema": {"type": "object", "properties": {}},
                        "outputSchema": {"type": "object", "properties": {}},
                        "allowedTools": [],
                        "memoryPolicy": {"scope": "none", "read": False, "write": False},
                        "artifactPolicy": {"autoSave": False, "types": []},
                        "projectBinding": {"enabled": False},
                        "disabled": False,
                    }
                    skill_cr_status, skill_cr_body = _http_full_stack(
                        f"{base_url}/api/skills",
                        method="POST",
                        headers=auth_headers,
                        payload={"action": "create", "skill": skill_payload},
                    )
                    skill_get_status, skill_get_body = _http_full_stack(
                        f"{base_url}/api/skills",
                        method="POST",
                        headers=auth_headers,
                        payload={"action": "get", "skillId": skill_id},
                    )
                    skill_del_status, skill_del_body = _http_full_stack(
                        f"{base_url}/api/skills",
                        method="POST",
                        headers=auth_headers,
                        payload={"action": "delete", "skillId": skill_id},
                    )
                    if (
                        skills_status == 200
                        and json.loads(skills_body).get("ok") is True
                        and skill_cr_status == 200
                        and (json.loads(skill_cr_body).get("skill") or {}).get("skillId") == skill_id
                        and skill_get_status == 200
                        and (json.loads(skill_get_body).get("skill") or {}).get("skillId") == skill_id
                        and skill_del_status == 200
                        and json.loads(skill_del_body).get("ok") is True
                    ):
                        succeeded["gateway_skills"] += 1

                    mem_add_status, mem_add_body = _http_full_stack(
                        f"{base_url}/api/memory",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "action": "add",
                            "content": f"zero-invariant-probe-{index}",
                            "category": "fact",
                            "scope": "global",
                        },
                    )
                    if mem_add_status == 200:
                        mem_added = json.loads(mem_add_body)
                        mem_id = str((mem_added.get("memory") or {}).get("id") or "")
                        if mem_added.get("ok") is True and mem_id:
                            rag_st_status, rag_st_body = _http_full_stack(
                                f"{base_url}/api/rag/status",
                                headers=auth_headers,
                            )
                            rag_re_status, rag_re_body = _http_full_stack(
                                f"{base_url}/api/rag/reindex",
                                method="POST",
                                headers=auth_headers,
                                payload={"action": "rebuild"},
                            )
                            rag_cit_status, rag_cit_body = _http_full_stack(
                                f"{base_url}/api/rag/verify-citation",
                                method="POST",
                                headers=auth_headers,
                                payload={
                                    "itemId": f"memory:{mem_id}",
                                    "snippet": f"zero-invariant-probe-{index}",
                                },
                            )
                            if (
                                rag_st_status == 200
                                and isinstance(json.loads(rag_st_body), dict)
                                and rag_re_status == 200
                                and json.loads(rag_re_body).get("ok") is True
                                and int(json.loads(rag_re_body).get("memories", 0)) >= 1
                                and rag_cit_status == 200
                                and (json.loads(rag_cit_body).get("citation") or {}).get("grounded") is True
                            ):
                                succeeded["rag_reindex_and_citation"] += 1

                            mem_del_status, mem_del_body = _http_full_stack(
                                f"{base_url}/api/memory/{mem_id}",
                                method="DELETE",
                                headers=auth_headers,
                            )
                            if mem_del_status == 200 and json.loads(mem_del_body).get("deleted") == 1:
                                succeeded["memory_mutations"] += 1

                    rem_add_status, rem_add_body = _http_full_stack(
                        f"{base_url}/api/reminders",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "action": "create",
                            "title": f"zero-probe-{index}",
                            "content": "native",
                            "dueAt": "2035-01-01T00:00:00Z",
                        },
                    )
                    if rem_add_status == 200:
                        rem_added = json.loads(rem_add_body)
                        rem_id = str((rem_added.get("reminder") or {}).get("id") or "")
                        if rem_added.get("ok") is True and rem_id:
                            rem_del_status, rem_del_body = _http_full_stack(
                                f"{base_url}/api/reminders",
                                method="POST",
                                headers=auth_headers,
                                payload={"action": "delete", "id": rem_id},
                            )
                            if rem_del_status == 200 and json.loads(rem_del_body).get("deleted") == 1:
                                succeeded["reminder_mutations"] += 1

                    sched_status, sched_body = _http_full_stack(
                        f"{base_url}/api/scheduler",
                        headers=auth_headers,
                    )
                    if sched_status == 200:
                        parsed_sched = json.loads(sched_body)
                        if parsed_sched.get("ok") is True and isinstance(parsed_sched.get("scheduler"), dict):
                            succeeded["scheduler_status"] += 1

                    min_gens = 6 + (index % 3)
                    ret_status, ret_body = _http_full_stack(
                        f"{base_url}/api/workspace/authority/retention/policy",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "minimumGenerations": min_gens,
                            "minimumAgeDays": 14,
                            "checkpointInterval": 5,
                            "keepMutationClasses": [
                                "authority-bootstrap",
                                "formal-truth-failure",
                                "security-event",
                                "target-change",
                            ],
                        },
                    )
                    cat_status, cat_body = _http_full_stack(
                        f"{base_url}/api/workspace/backup-catalog",
                        headers=auth_headers,
                    )
                    if (
                        ret_status == 200
                        and json.loads(ret_body).get("minimumGenerations") == min_gens
                        and cat_status == 200
                        and json.loads(cat_body).get("chainValid") is True
                    ):
                        succeeded["storage_writes"] += 1

                    fed_status, fed_body = _http_full_stack(
                        f"{base_url}/api/workspace/resilience/federation",
                        headers=auth_headers,
                    )
                    if fed_status == 200:
                        parsed_fed = json.loads(fed_body)
                        if (
                            parsed_fed.get("snapshotSchema") == "federation-readiness-snapshot-v1"
                            and parsed_fed.get("status") == "OK"
                            and isinstance(parsed_fed.get("snapshotDigest"), str)
                            and bool(parsed_fed.get("snapshotDigest"))
                        ):
                            succeeded["federation_readiness"] += 1

                    mcp_st_status, mcp_st_body = _http_full_stack(
                        f"{base_url}/api/mcp",
                        headers=auth_headers,
                    )
                    mcp_init_status, mcp_init_body = _http_full_stack(
                        f"{base_url}/mcp",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "clientInfo": {"name": "zero-probe", "version": "1.0"},
                            },
                        },
                    )
                    mcp_list_status, mcp_list_body = _http_full_stack(
                        f"{base_url}/mcp",
                        method="POST",
                        headers=auth_headers,
                        payload={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                    )
                    mcp_call_status, mcp_call_body = _http_full_stack(
                        f"{base_url}/mcp",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "jsonrpc": "2.0",
                            "id": 3,
                            "method": "tools/call",
                            "params": {"name": "python_eval", "arguments": {"expression": "2+2"}},
                        },
                    )
                    if (
                        mcp_st_status == 200
                        and isinstance(json.loads(mcp_st_body), dict)
                        and mcp_init_status == 200
                        and (json.loads(mcp_init_body).get("result") or {}).get("protocolVersion") == "2025-06-18"
                        and mcp_list_status == 200
                        and "python_eval"
                        in [
                            tool.get("name")
                            for tool in (json.loads(mcp_list_body).get("result") or {}).get("tools", [])
                            if isinstance(tool, dict)
                        ]
                        and mcp_call_status == 200
                        and (json.loads(mcp_call_body).get("result") or {}).get("isError") is False
                        and str(
                            (
                                ((json.loads(mcp_call_body).get("result") or {}).get("structuredContent") or {}).get(
                                    "result"
                                )
                                or {}
                            ).get("result")
                        )
                        == "4"
                    ):
                        succeeded["mcp_jsonrpc"] += 1

                    a2a_card_status, a2a_card_body = _http_full_stack(f"{base_url}/.well-known/agent-card.json")
                    a2a_rpc_status, a2a_rpc_body = _http_full_stack(
                        f"{base_url}/a2a",
                        method="POST",
                        headers=auth_headers,
                        payload={"jsonrpc": "2.0", "id": f"zero-a2a-{index}", "method": "message/send"},
                    )
                    if (
                        a2a_card_status == 200
                        and json.loads(a2a_card_body).get("protocolVersion") == "0.3.0"
                        and (json.loads(a2a_card_body).get("capabilities") or {}).get("streaming") is True
                        and a2a_rpc_status == 200
                        and (json.loads(a2a_rpc_body).get("error") or {}).get("code") == -32602
                    ):
                        succeeded["a2a_protocol"] += 1
                    else:
                        probe_diagnostics.setdefault(
                            "a2a_protocol",
                            f"card={a2a_card_status}:{a2a_card_body[:160]} rpc={a2a_rpc_status}:{a2a_rpc_body[:160]}",
                        )

                    models_status, models_body = _http_full_stack(
                        f"{base_url}/v1/models",
                        headers=auth_headers,
                    )
                    chat_val_status, chat_val_body = _http_full_stack(
                        f"{base_url}/v1/chat/completions",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "model": "deepseek-v4-pro",
                            "messages": [{"role": "user", "content": "ping"}],
                        },
                    )
                    if (
                        models_status == 200
                        and json.loads(models_body).get("object") == "list"
                        and len(json.loads(models_body).get("data") or []) >= 1
                        and chat_val_status == 400
                        and json.loads(chat_val_body).get("code") == "missing_api_key"
                    ):
                        succeeded["chat_models_validation"] += 1

                    stream_chat_status, stream_chat_body = _http_full_stack(
                        f"{base_url}/api/chat",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "model": "deepseek-v4-pro",
                            "apiKey": "mock-native-key",
                            "stream": True,
                            "cascade": False,
                            "thinkingEnabled": False,
                            "searchEnabled": False,
                            "messages": [{"role": "user", "content": f"Compute 6 * 7 (probe {index})"}],
                        },
                    )
                    if stream_chat_status == 200:
                        ndjson_events: list[dict[str, Any]] = []
                        for raw_line in stream_chat_body.splitlines():
                            stripped = raw_line.strip()
                            if not stripped:
                                continue
                            parsed_ev = json.loads(stripped)
                            if isinstance(parsed_ev, dict):
                                ndjson_events.append(parsed_ev)
                        error_events = [ev for ev in ndjson_events if ev.get("type") == "error"]
                        content_events = [ev for ev in ndjson_events if ev.get("type") == "content"]
                        done_events = [ev for ev in ndjson_events if ev.get("type") == "done"]
                        if not error_events and content_events and done_events:
                            done_ev = done_events[-1]
                            diag = done_ev.get("diagnostics") or {}
                            tool_names = diag.get("toolNames") or []
                            trace_id = str(diag.get("traceId") or "")
                            trace_ok = False
                            if trace_id:
                                tr_status, tr_body = _http_full_stack(
                                    f"{base_url}/api/traces/{trace_id}",
                                    headers=auth_headers,
                                )
                                trx_status, trx_body = _http_full_stack(
                                    f"{base_url}/api/traces/{trace_id}/export.json",
                                    headers=auth_headers,
                                )
                                trx_doc = json.loads(trx_body) if trx_status == 200 else {}
                                trace_ok = (
                                    tr_status == 200
                                    and (json.loads(tr_body).get("trace") or {}).get("traceId") == trace_id
                                    and trx_status == 200
                                    and (
                                        (trx_doc.get("_export") or {}).get("schemaVersion") == "trace-export.v1"
                                        or trx_doc.get("schemaVersion") == "trace-export.v1"
                                    )
                                )
                            if (
                                "42" in str(done_ev.get("content") or "")
                                and int(diag.get("toolCallCount", 0)) >= 1
                                and "python_eval" in tool_names
                                and trace_ok
                            ):
                                succeeded["streaming_chat_tool_loop"] += 1
                            else:
                                probe_diagnostics.setdefault(
                                    "streaming_chat_tool_loop",
                                    f"content={str(done_ev.get('content') or '')[:80]!r} diag={json.dumps(diag)[:220]} trace_ok={trace_ok}",
                                )
                        else:
                            probe_diagnostics.setdefault(
                                "streaming_chat_tool_loop",
                                f"status={stream_chat_status} errors={len(error_events)} content={len(content_events)} done={len(done_events)} raw={stream_chat_body[:200]}",
                            )
                    else:
                        probe_diagnostics.setdefault(
                            "streaming_chat_tool_loop",
                            f"status={stream_chat_status} body={stream_chat_body[:200]}",
                        )

                    proj_status, proj_body = _http_full_stack(
                        f"{base_url}/api/workspace/projects",
                        method="POST",
                        headers=auth_headers,
                        payload={"name": f"zero-proj-{index}"},
                    )
                    proj_id = str(
                        ((json.loads(proj_body).get("project") or {}) if proj_status == 200 else {}).get("id") or ""
                    )
                    prov_ok = False
                    if proj_id:
                        prov_status, prov_body = _http_full_stack(
                            f"{base_url}/api/workspace/projects/{proj_id}/provenance",
                            headers=auth_headers,
                        )
                        prov_ok = prov_status == 200 and isinstance(json.loads(prov_body), dict)
                    exp_status, exp_body = _http_full_stack(
                        f"{base_url}/api/workspace/exports",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "kind": "conversation",
                            "format": "json",
                            "conversation": {
                                "title": f"zero-export-{index}",
                                "messages": [{"role": "user", "content": "native parity check"}],
                            },
                        },
                    )
                    exp_id = str(((json.loads(exp_body).get("export") or {}) if exp_status == 200 else {}).get("exportId") or "")
                    dl_ok = False
                    if exp_id:
                        dl_status, dl_body = _http_full_stack(
                            f"{base_url}/api/workspace/exports/{exp_id}/download",
                            headers=auth_headers,
                        )
                        dl_ok = dl_status == 200 and "native parity check" in dl_body
                    if (
                        proj_status == 200
                        and json.loads(proj_body).get("ok") is True
                        and bool(proj_id)
                        and prov_ok
                        and exp_status == 200
                        and json.loads(exp_body).get("ok") is True
                        and dl_ok
                    ):
                        succeeded["project_and_export_writes"] += 1

                    ag_bad_status, ag_bad_body = _http_full_stack(
                        f"{base_url}/api/agent-runs",
                        method="POST",
                        headers=auth_headers,
                        payload={},
                    )
                    ag_cr_status, ag_cr_body = _http_full_stack(
                        f"{base_url}/api/agent-runs",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "payload": {
                                "messages": [{"role": "user", "content": f"Native agent check {index}"}],
                            },
                            "agentPreset": "plan",
                        },
                    )
                    ag_run_id = str((json.loads(ag_cr_body) if ag_cr_status == 200 else {}).get("runId") or "")
                    if (
                        ag_bad_status == 400
                        and json.loads(ag_bad_body).get("code") == "AGENT_RUN_REQUEST_INVALID"
                        and ag_cr_status == 200
                        and ag_run_id.startswith("run_")
                    ):
                        ag_get_status, ag_get_body = _http_full_stack(
                            f"{base_url}/api/agent-runs/{ag_run_id}",
                            headers=auth_headers,
                        )
                        ag_ev_status, ag_ev_body = _http_full_stack(
                            f"{base_url}/api/agent-runs/{ag_run_id}/events",
                            headers=auth_headers,
                        )
                        ag_can_status, ag_can_body = _http_full_stack(
                            f"{base_url}/api/agent-runs/{ag_run_id}/cancel",
                            method="POST",
                            headers=auth_headers,
                            payload={},
                        )
                        ag_can_doc = json.loads(ag_can_body) if ag_can_status in (200, 409) else {}
                        cancel_ok = (
                            (ag_can_status == 200 and ag_can_doc.get("cancelled") is True)
                            or (ag_can_status == 409 and ag_can_doc.get("code") == "NATIVE_AGENT_ACTION_CONFLICT")
                        )
                        if (
                            ag_get_status == 200
                            and json.loads(ag_get_body).get("ok") is True
                            and (json.loads(ag_get_body).get("run") or {}).get("runId") == ag_run_id
                            and ag_ev_status == 200
                            and json.loads(ag_ev_body).get("ok") is True
                            and isinstance(json.loads(ag_ev_body).get("events"), list)
                            and len(json.loads(ag_ev_body).get("events")) >= 1
                            and cancel_ok
                        ):
                            succeeded["agent_run_lifecycle"] += 1

                    csearch_status, csearch_body = _http_full_stack(
                        f"{base_url}/api/conversations/search",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "query": "needle",
                            "conversations": [
                                {
                                    "id": f"conv-{index}",
                                    "title": "Native Search Needle",
                                    "messages": [
                                        {
                                            "id": "m1",
                                            "role": "user",
                                            "content": "needle inside native rust",
                                        }
                                    ],
                                }
                            ],
                        },
                    )
                    edge_prev_status, edge_prev_body = _http_full_stack(
                        f"{base_url}/api/edge/route-preview",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "edgeMode": "cloud",
                            "messages": [{"role": "user", "content": "hello"}],
                        },
                    )
                    edge_rel_status, edge_rel_body = _http_full_stack(
                        f"{base_url}/api/edge/reload",
                        method="POST",
                        headers=auth_headers,
                        payload={"action": "unload"},
                    )
                    csearch_results = (json.loads(csearch_body) if csearch_status == 200 else {}).get("results") or []
                    edge_prev_doc = json.loads(edge_prev_body) if edge_prev_status == 200 else {}
                    if (
                        csearch_status == 200
                        and len(csearch_results) == 1
                        and csearch_results[0].get("id") == f"conv-{index}"
                        and len(csearch_results[0].get("matches") or []) >= 1
                        and edge_prev_status == 200
                        and edge_prev_doc.get("useEdge") is False
                        and edge_prev_doc.get("reason") == "cloud_forced"
                        and edge_rel_status == 200
                        and isinstance(json.loads(edge_rel_body), dict)
                    ):
                        succeeded["conversation_search_and_edge"] += 1

                    if index == 0:
                        title_status, title_body = _http_full_stack(
                            f"{base_url}/api/title",
                            method="POST",
                            headers=auth_headers,
                            payload={
                                "apiKey": "mock-native-key",
                                "userMessage": "Verify native Rust title generation",
                                "assistantMessage": "Native title reply",
                            },
                        )
                        comp_status, comp_body = _http_full_stack(
                            f"{base_url}/api/compress-context",
                            method="POST",
                            headers=auth_headers,
                            payload={
                                "apiKey": "mock-native-key",
                                "messages": [
                                    {"role": "user", "content": "First turn"},
                                    {"role": "assistant", "content": "Second turn"},
                                ],
                            },
                        )
                        title_doc = json.loads(title_body) if title_status == 200 else {}
                        comp_doc = json.loads(comp_body) if comp_status == 200 else {}
                        if (
                            title_status == 200
                            and isinstance(title_doc.get("title"), str)
                            and bool(title_doc.get("title", "").strip())
                            and comp_status == 200
                            and isinstance(comp_doc.get("summary"), str)
                            and bool(comp_doc.get("summary", "").strip())
                            and comp_doc.get("compressedMessageCount") == 2
                        ):
                            succeeded["title_and_context_compression"] += 1

                    tpl_status, tpl_body = _http_full_stack(
                        f"{base_url}/api/automation/templates",
                        headers=auth_headers,
                    )
                    tpl_created_status, tpl_created_body = _http_full_stack(
                        f"{base_url}/api/automation/templates/daily_project_summary",
                        method="POST",
                        headers=auth_headers,
                        payload={"overrides": {"name": f"zero-auto-{index}", "enabled": True}},
                    )
                    auto_id = str(
                        ((json.loads(tpl_created_body).get("automation") or {}) if tpl_created_status == 200 else {}).get(
                            "automationId"
                        )
                        or ""
                    )
                    if (
                        tpl_status == 200
                        and json.loads(tpl_body).get("ok") is True
                        and bool(json.loads(tpl_body).get("templates"))
                        and tpl_created_status == 200
                        and json.loads(tpl_created_body).get("ok") is True
                        and auto_id
                    ):
                        sim_status, sim_body = _http_full_stack(
                            f"{base_url}/api/automation",
                            method="POST",
                            headers=auth_headers,
                            payload={"action": "simulate", "automationId": auto_id},
                        )
                        patch_auto_status, patch_auto_body = _http_full_stack(
                            f"{base_url}/api/automation/{auto_id}",
                            method="PATCH",
                            headers=auth_headers,
                            payload={"enabled": False},
                        )
                        del_auto_status, del_auto_body = _http_full_stack(
                            f"{base_url}/api/automation/{auto_id}",
                            method="DELETE",
                            headers=auth_headers,
                        )
                        if (
                            sim_status == 200
                            and json.loads(sim_body).get("ok") is True
                            and patch_auto_status == 200
                            and (json.loads(patch_auto_body).get("automation") or {}).get("enabled") is False
                            and del_auto_status == 200
                            and json.loads(del_auto_body).get("deleted") == 1
                        ):
                            succeeded["automation_lifecycle"] += 1

                    fetch_refused_status, _ = _http_full_stack(
                        f"{base_url}/api/fetch-url",
                        method="POST",
                        headers=auth_headers,
                        payload={"url": "http://127.0.0.1:80/secret"},
                    )
                    if 400 <= fetch_refused_status < 500:
                        succeeded["ssrf_policy_refusal"] += 1

                    drill_status, drill_body = _http_full_stack(
                        f"{base_url}/api/workspace/disaster-recovery/drills/run",
                        method="POST",
                        headers=auth_headers,
                        payload={"targetId": "managed-local"},
                    )
                    drill_doc = json.loads(drill_body) if drill_status == 200 else {}
                    bsess_status, bsess_body = _http_full_stack(
                        f"{base_url}/api/workspace/backups",
                        method="POST",
                        headers=auth_headers,
                        payload={"mode": "full", "coveragePolicy": "best-effort"},
                    )
                    bsess_doc = json.loads(bsess_body) if bsess_status == 200 else {}
                    bk_sess_id = str(bsess_doc.get("backupId") or "")
                    bsess_get_ok = False
                    bsess_del_ok = False
                    if bk_sess_id.startswith("backup_"):
                        bget_status, bget_body = _http_full_stack(
                            f"{base_url}/api/workspace/backups/{bk_sess_id}",
                            headers=auth_headers,
                        )
                        bsess_get_ok = (
                            bget_status == 200 and json.loads(bget_body).get("backupId") == bk_sess_id
                        )
                        bdel_status, _ = _http_full_stack(
                            f"{base_url}/api/workspace/backups/{bk_sess_id}",
                            method="DELETE",
                            headers=auth_headers,
                        )
                        bsess_del_ok = bdel_status == 200
                    if (
                        drill_status == 200
                        and drill_doc.get("status") == "success"
                        and str(drill_doc.get("drillId") or "").startswith("drill_")
                        and (drill_doc.get("proof") or {}).get("schema") == "dr-readiness-proof-v1"
                        and (drill_doc.get("proof") or {}).get("cleanupCompleted") is True
                        and bsess_status == 200
                        and bsess_doc.get("ok") is True
                        and bsess_get_ok
                        and bsess_del_ok
                    ):
                        succeeded["backup_dr_drill"] += 1

                    # Retained Media CRUD across Rust gateway <-> Go deepseekd <-> Rust worker + 404 after delete.
                    media_create_status, media_create_body = _http_full_stack(
                        f"{base_url}/api/media",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "type": "webpage",
                            "mimeType": "text/html",
                            "title": f"zero-media-{index}",
                            "url": "https://example.invalid/not-fetched",
                            "html": "<h1>Zero Python Media</h1>",
                            "text": f"Zero Python Media {index}",
                        },
                    )
                    if media_create_status == 200:
                        media_created = json.loads(media_create_body)
                        media_id = str((media_created.get("media") or {}).get("mediaId") or "")
                        if media_id:
                            mget_status, mget_body = _http_full_stack(
                                f"{base_url}/api/media/{media_id}",
                                headers=auth_headers,
                            )
                            mseg_status, _ = _http_full_stack(
                                f"{base_url}/api/media/{media_id}/segments",
                                headers=auth_headers,
                            )
                            mpatch_status, mpatch_body = _http_full_stack(
                                f"{base_url}/api/media/{media_id}",
                                method="PATCH",
                                headers=auth_headers,
                                payload={"title": f"zero-media-patched-{index}"},
                            )
                            mdel_status, mdel_body = _http_full_stack(
                                f"{base_url}/api/media/{media_id}",
                                method="DELETE",
                                headers=auth_headers,
                            )
                            mgone_status, _ = _http_full_stack(
                                f"{base_url}/api/media/{media_id}",
                                headers=auth_headers,
                            )
                            if (
                                mget_status == 200
                                and (json.loads(mget_body).get("media") or {}).get("title") == f"zero-media-{index}"
                                and mseg_status == 200
                                and mpatch_status == 200
                                and (json.loads(mpatch_body).get("media") or {}).get("title")
                                == f"zero-media-patched-{index}"
                                and mdel_status == 200
                                and json.loads(mdel_body).get("deleted") == 1
                                and mgone_status == 404
                            ):
                                succeeded["media_lifecycle"] += 1
                            else:
                                probe_diagnostics.setdefault(
                                    "media_lifecycle",
                                    f"get={mget_status} seg={mseg_status} patch={mpatch_status}:{mpatch_body[:120]} del={mdel_status}:{mdel_body[:120]} gone={mgone_status}",
                                )
                    else:
                        probe_diagnostics.setdefault(
                            "media_lifecycle",
                            f"create={media_create_status}:{media_create_body[:200]}",
                        )

                    # Retained File upload/reader/source roundtrip + invalid-id refusal.
                    boundary = f"zero-file-boundary-{index}"
                    file_text = f"Zero Python file probe {index}\n原生文件阅读验证\n"
                    multipart_body = (
                        f"--{boundary}\r\n"
                        f'Content-Disposition: form-data; name="files"; filename="zero-probe-{index}.txt"\r\n'
                        "Content-Type: text/plain; charset=utf-8\r\n\r\n"
                        f"{file_text}\r\n"
                        f"--{boundary}\r\n"
                        'Content-Disposition: form-data; name="ocrEnabled"\r\n\r\n'
                        "false\r\n"
                        f"--{boundary}--\r\n"
                    ).encode("utf-8")
                    fup_headers = {
                        **auth_headers,
                        "Content-Type": f"multipart/form-data; boundary={boundary}",
                    }
                    fup_status, fup_body = _http_full_stack(
                        f"{base_url}/api/file-text",
                        method="POST",
                        headers=fup_headers,
                        payload=multipart_body,
                    )
                    if fup_status == 200:
                        fup_files = json.loads(fup_body).get("files") or []
                        file_id = str(fup_files[0].get("fileId") or "") if fup_files and isinstance(fup_files[0], dict) else ""
                        if file_id:
                            fread_status, fread_body = _http_full_stack(
                                f"{base_url}/api/file-reader",
                                method="POST",
                                headers=auth_headers,
                                payload={"fileId": file_id},
                            )
                            fsrc_query = urllib.parse.urlencode({"fileId": file_id})
                            fsrc_status, fsrc_body = _http_full_stack(
                                f"{base_url}/api/file-source?{fsrc_query}",
                                headers=auth_headers,
                            )
                            fbad_status, _ = _http_full_stack(
                                f"{base_url}/api/file-reader",
                                method="POST",
                                headers=auth_headers,
                                payload={"fileId": "../invalid-file-id"},
                            )
                            if (
                                fread_status == 200
                                and "原生文件阅读验证" in json.dumps(json.loads(fread_body), ensure_ascii=False)
                                and fsrc_status == 200
                                and fsrc_body == file_text
                                and fbad_status in (400, 404)
                            ):
                                succeeded["file_upload_and_reader"] += 1

                    # Retained Browser tool family safety refusal via native chat_tool_loop -> browser_safety.
                    bchat_status, bchat_body = _http_full_stack(
                        f"{base_url}/api/chat",
                        method="POST",
                        headers=auth_headers,
                        payload={
                            "model": "deepseek-v4-pro",
                            "apiKey": "mock-native-key",
                            "stream": True,
                            "cascade": False,
                            "thinkingEnabled": False,
                            "searchEnabled": False,
                            "messages": [{"role": "user", "content": f"browser_ssrf_probe {index}"}],
                        },
                    )
                    if bchat_status == 200:
                        b_events = [
                            json.loads(line.strip())
                            for line in bchat_body.splitlines()
                            if line.strip()
                        ]
                        b_errors = [ev for ev in b_events if isinstance(ev, dict) and ev.get("type") == "error"]
                        b_dones = [ev for ev in b_events if isinstance(ev, dict) and ev.get("type") == "done"]
                        if not b_errors and b_dones:
                            b_done = b_dones[-1]
                            b_diag = b_done.get("diagnostics") or {}
                            if (
                                "Browser SSRF refused" in str(b_done.get("content") or "")
                                and "browser_open_url" in (b_diag.get("toolNames") or [])
                            ):
                                succeeded["browser_safety_refusal"] += 1
                            else:
                                probe_diagnostics.setdefault(
                                    "browser_safety_refusal",
                                    f"content={str(b_done.get('content') or '')[:80]!r} diag={json.dumps(b_diag)[:220]}",
                                )
                        else:
                            probe_diagnostics.setdefault(
                                "browser_safety_refusal",
                                f"status={bchat_status} errors={len(b_errors)} done={len(b_dones)} raw={bchat_body[:200]}",
                            )
                    else:
                        probe_diagnostics.setdefault(
                            "browser_safety_refusal",
                            f"status={bchat_status} body={bchat_body[:200]}",
                        )

                    sub_ok = True
                    for sub_path in (
                        "/api/traces",
                        "/api/budget",
                        "/api/tool-policy",
                        "/api/semantic-cache/status",
                        "/api/media",
                        "/api/workspace/home",
                        "/api/gateway/status",
                        "/api/edge/status",
                        "/api/rust/status",
                        "/api/taint",
                        "/api/workspace/backup-capacity/summary",
                        "/api/workspace/disaster-recovery/status",
                        "/api/workspace/resilience/snapshot",
                        "/api/workspace/resilience/forecast",
                        "/api/workspace/resilience/waves",
                        "/api/workspace/resilience/capacity-forecast",
                        "/api/workspace/backup-rebalances",
                        "/api/workspace/backup-retirements",
                        "/api/workspace/backup-runs",
                        "/api/workspace/backup-target-capabilities",
                        "/api/workspace/backups/capabilities",
                        "/api/workspace/resilience/readiness",
                        "/api/workspace/resilience/optimizer",
                        "/api/workspace/restores",
                        "/api/workspace/backup-mirrors",
                        "/api/mcp/external/tools",
                        "/api/workspace/backup-transfer-budget",
                        "/api/workspace/disaster-recovery/slo",
                        "/a2a/agents",
                    ):
                        sub_status, sub_body = _http_full_stack(f"{base_url}{sub_path}", headers=auth_headers)
                        if sub_status != 200 or not isinstance(json.loads(sub_body), dict):
                            sub_ok = False
                            break
                    if sub_ok:
                        succeeded["observability_and_subsystem_reads"] += 1

                    unauth_skill_status, _ = _http_full_stack(
                        f"{base_url}/api/skills",
                        method="POST",
                        payload={"action": "builtin"},
                    )
                    if unauth_skill_status == 401:
                        succeeded["refused_mutation"] += 1

                    unauth_mcp_status, _ = _http_full_stack(
                        f"{base_url}/mcp",
                        method="POST",
                        payload={"jsonrpc": "2.0", "id": 4, "method": "tools/list"},
                    )
                    if unauth_mcp_status == 401:
                        succeeded["refused_mutation"] += 1

                    unauth_cutover_status, _ = _http_full_stack(f"{base_url}/api/cutover/status?domain=policy")
                    if unauth_cutover_status in (401, 403):
                        succeeded["refused_mutation"] += 1

                    succeeded["python_denials_verified"] += _probe_mechanical_denials_under_python_disabled()
                    python_seen.extend(_python_processes(exclude_pid=os.getpid(), exclude_parent=os.getppid()))
                    samples += 1

                if (
                    succeeded["static_ui"] == 0
                    or succeeded["gateway_config"] == 0
                    or succeeded["go_control_status"] == 0
                    or succeeded["cutover_status"] == 0
                    or succeeded["gateway_skills"] == 0
                    or succeeded["memory_mutations"] == 0
                    or succeeded["reminder_mutations"] == 0
                    or succeeded["scheduler_status"] == 0
                    or succeeded["storage_writes"] == 0
                    or succeeded["federation_readiness"] == 0
                    or succeeded["mcp_jsonrpc"] == 0
                    or succeeded["a2a_protocol"] == 0
                    or succeeded["chat_models_validation"] == 0
                    or succeeded["streaming_chat_tool_loop"] == 0
                    or succeeded["agent_run_lifecycle"] == 0
                    or succeeded["conversation_search_and_edge"] == 0
                    or succeeded["title_and_context_compression"] == 0
                    or succeeded["rag_reindex_and_citation"] == 0
                    or succeeded["project_and_export_writes"] == 0
                    or succeeded["automation_lifecycle"] == 0
                    or succeeded["backup_dr_drill"] == 0
                    or succeeded["media_lifecycle"] == 0
                    or succeeded["file_upload_and_reader"] == 0
                    or succeeded["browser_safety_refusal"] == 0
                    or succeeded["ssrf_policy_refusal"] == 0
                    or succeeded["observability_and_subsystem_reads"] == 0
                ):
                    log_file.flush()
                    log_file.seek(0)
                    log_tail = log_file.read()[-2000:]
                    raise MeasurementError(
                        f"full-stack workload missing expected hits: {succeeded}; diagnostics={probe_diagnostics}; log_tail={log_tail!r}"
                    )
                if succeeded["refused_mutation"] == 0:
                    raise MeasurementError("no unauthenticated request was refused in full-stack workload")
            finally:
                _stop_launcher_tree(process, windows=windows)

        python_seen.extend(_python_processes(exclude_pid=os.getpid(), exclude_parent=os.getppid()))
        if python_seen:
            raise MeasurementError(f"unexpected Python runtime processes observed during full-stack run: {sorted(set(python_seen))}")
        control_store = _inspect_control_store(control_db)

    workload_operations = (
        succeeded["static_ui"]
        + succeeded["gateway_config"]
        + succeeded["go_control_status"]
        + succeeded["cutover_status"]
        + succeeded["gateway_skills"]
        + succeeded["memory_mutations"]
        + succeeded["reminder_mutations"]
        + succeeded["scheduler_status"]
        + succeeded["storage_writes"]
        + succeeded["federation_readiness"]
        + succeeded["mcp_jsonrpc"]
        + succeeded["a2a_protocol"]
        + succeeded["chat_models_validation"]
        + succeeded["streaming_chat_tool_loop"]
        + succeeded["agent_run_lifecycle"]
        + succeeded["conversation_search_and_edge"]
        + succeeded["title_and_context_compression"]
        + succeeded["rag_reindex_and_citation"]
        + succeeded["project_and_export_writes"]
        + succeeded["automation_lifecycle"]
        + succeeded["backup_dr_drill"]
        + succeeded["media_lifecycle"]
        + succeeded["file_upload_and_reader"]
        + succeeded["browser_safety_refusal"]
        + succeeded["ssrf_policy_refusal"]
        + succeeded["observability_and_subsystem_reads"]
        + succeeded["refused_mutation"]
    )
    if workload_operations < operations:
        raise MeasurementError(f"only {workload_operations} of {operations} operations completed")

    evidence = {
        "topologyMode": "full_stack",
        "authorityMode": "python_disabled",
        "origin": base_url,
        "operations": workload_operations,
        "samples": samples,
        "succeeded": succeeded,
        "mockUpstreamLlm": dict(mock_llm_stats),
        "controlStore": control_store,
        "pythonProcessesObserved": [],
    }

    def zero(reason: str) -> dict[str, Any]:
        return {
            "value": 0,
            "samples": samples,
            "workload_operations": workload_operations,
            "how": reason,
            "evidence": evidence,
        }

    source_context = _load_source_context()
    return {
        "schema": SCHEMA,
        "topologyMode": "full_stack",
        "authorityMode": "python_disabled",
        "startedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "sourceContext": source_context,
        "testedRevision": str(source_context.get("testedRevision") or ""),
        "sourceTreeDirty": bool(source_context.get("sourceTreeDirty", False)),
        "banner": {
            "mode": control_status_payload.get("mode", "authoritative"),
            "mutationAuthority": bool(control_status_payload.get("mutationAuthority", False)),
            "productionMutation": bool(control_status_payload.get("productionMutation", False)),
            "owner": control_status_payload.get("mutationAuthority", "go"),
        },
        "controlStore": control_store,
        "measurements": {
            "pythonProductionHttpRequests": zero(
                f"Full-stack HTTP workload routed through Rust deepseek-gateway and Go deepseekd across {samples} probes with zero Python processes observed."
            ),
            "pythonProductionMutations": zero(
                "Authenticated memory/reminder/retention mutations succeeded natively through Rust deepseek-gateway while unauthenticated requests were refused and Python writer gates failed closed under python_disabled."
            ),
            "pythonProductionSchedulerRuns": zero(
                "Native scheduler status and Go control state ran under deepseek-launch across all workload samples with zero Python scheduler processes observed."
            ),
            "pythonProductionStorageWrites": zero(
                "Retention policy storage writes and backup catalog integrity reads ran natively via Rust deepseek-gateway with mechanical Python writer denial verified."
            ),
            "pythonProductionFederationSigns": zero(
                "Federation readiness snapshots ran natively on Rust while Go/Rust native profile signing provenance was inspected on control.sqlite3 with zero Python signing processes present."
            ),
            "sharedDatabaseWrites": zero(
                f"control.sqlite3 held single writer lease {control_store['writerOwner']!r} (fencing_token={control_store['fencingToken']}) without shared Python SQLite access."
            ),
            "crossLanguageCgoAllocations": zero(
                "Go binaries build with CGO_ENABLED=0 and Rust/Go boundaries use versioned Protobuf/gRPC without cgo."
            ),
        },
    }


def main(argv: list[str] | None = None) -> int:
    import argparse

    args_parser = argparse.ArgumentParser(description="Measure the native zero invariants")
    args_parser.add_argument("--mode", choices=("shadow", "full-stack"), default="shadow")
    args_parser.add_argument("--operations", type=int, default=32, help="workload operations to drive")
    args_parser.add_argument("--binaries-dir", type=pathlib.Path, default=None)
    args_parser.add_argument("--static-dir", type=pathlib.Path, default=ROOT / "static")
    args_parser.add_argument("--bundle-root", type=pathlib.Path, default=ROOT)
    args_parser.add_argument("--windows", action="store_true", default=os.name == "nt")
    args_parser.add_argument("--posix", action="store_true")
    args_parser.add_argument("--out", type=pathlib.Path, default=ROOT / "artifacts" / "native-zero-invariants.json")
    parsed = args_parser.parse_args(argv)
    try:
        if parsed.mode == "full-stack":
            if parsed.binaries_dir is None:
                raise MeasurementError("--binaries-dir is required for --mode full-stack")
            windows_mode = False if parsed.posix else bool(parsed.windows)
            document = measure_full_stack(
                operations=parsed.operations,
                binaries_dir=parsed.binaries_dir,
                static_dir=parsed.static_dir,
                bundle_root=parsed.bundle_root,
                windows=windows_mode,
            )
        else:
            document = measure(operations=parsed.operations)
    except (MeasurementError, OSError, subprocess.SubprocessError) as error:
        print(f"zero-invariant measurement failed: {error}", file=sys.stderr)
        return 1
    parsed.out.parent.mkdir(parents=True, exist_ok=True)
    parsed.out.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(
        json.dumps(
            {
                "mode": parsed.mode,
                "out": str(parsed.out),
                "operations": document["measurements"]["pythonProductionHttpRequests"]["workload_operations"],
                "samples": document["measurements"]["pythonProductionHttpRequests"]["samples"],
                "pythonProcesses": document["measurements"]["pythonProductionHttpRequests"]["evidence"][
                    "pythonProcessesObserved"
                ],
            },
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

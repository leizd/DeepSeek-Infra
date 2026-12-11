#!/usr/bin/env python3
"""Verify real-process Rust data-store cutover, public writes, restart, and rollback.

Exercises isolated legacy Python data -> mechanical writer denial checks under
`python_disabled` -> fenced S0 export/verify/snapshot/import (and duplicate-import
refusal) -> real `deepseek-gateway` reads & `409 NATIVE_*_WRITE_NOT_OWNED` refusals
under `python_authoritative` -> authenticated public writes under `python_disabled`
-> restart persistence -> `rollback_store` restoration & post-rollback restart check.
"""

from __future__ import annotations

import argparse
from collections.abc import Iterator
import contextlib
import hashlib
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
from urllib.parse import urlparse

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from deepseek_infra.infra.diagnostics.evidence_revision import capture_source_context  # noqa: E402
from scripts import native_workspace_store_cutover as cutover  # noqa: E402
from scripts.archived_workspace_oracle import ARCHIVE_COMMIT, run_source, workspace_json  # noqa: E402

SCHEMA = "native-rust-store-cutover-v1"
SUPPORTED_DOMAINS = (
    "authority_retention_store",
    "backup_catalog_store",
    "backup_component_cache_store",
    "backup_dr_ledger_store",
    "backup_drain_store",
    "backup_index_store",
    "backup_replication_store",
    "backup_retention_store",
    "backup_retirement_store",
    "backup_run_plan_store",
    "backup_spool_store",
    "backup_write_continuity_store",
    "resilience_capacity_store",
    "resilience_scheduler_store",
    "restore_staging_store",
    "memory_store",
    "reminders_store",
    "project_metadata_store",
    "automation_store",
    "skills_store",
    "semantic_cache_store",
    "local_rag_store",
    "resilience_risk_store",
    "resilience_slo_store",
    "resilience_journal_store",
    "resilience_wave_store",
    "generated_files_store",
    "observability_trace_store",
    "budget_ledger_store",
    "tool_audit_store",
    "file_cache_store",
    "media_library_store",
    "scheduler_dlq_store",
    "request_queue_store",
    "frontend_mirror_store",
    "resilience_policy_store",
    "resilience_cost_store",
    "resilience_optimizer_store",
    "search_cache_store",
    "browser_state_store",
)
S0_STORE_DIRS: tuple[tuple[str, str], ...] = (
    ("authority_retention_store", ".backup-authority-retention"),
    ("backup_catalog_store", ".backups"),
    ("backup_component_cache_store", ".backup-component-cache"),
    ("backup_dr_ledger_store", ".backup-dr"),
    ("backup_drain_store", ".backup-drains"),
    ("backup_index_store", ".backup-index"),
    ("backup_replication_store", ".backup-rebalance"),
    ("backup_retention_store", ".backup-retention"),
    ("backup_retirement_store", ".backup-retirements"),
    ("backup_run_plan_store", ".backup-run-plans"),
    ("backup_spool_store", ".backup-spool"),
    ("backup_write_continuity_store", ".backup-continuity"),
    ("resilience_capacity_store", ".resilience-capacity"),
    ("resilience_scheduler_store", ".resilience-scheduler"),
    ("restore_staging_store", ".restore-staging"),
)
CORE_STORE_DIRS: tuple[tuple[str, str], ...] = (
    ("memory_store", ".memory"),
    ("reminders_store", ".reminders"),
    ("project_metadata_store", ".projects"),
    ("automation_store", ".automation"),
    ("skills_store", ".skills"),
    ("semantic_cache_store", ".semantic-cache"),
    ("local_rag_store", ".local-rag"),
    ("resilience_risk_store", ".resilience-risk"),
    ("resilience_slo_store", ".resilience-slo"),
    ("resilience_journal_store", ".resilience-journal"),
    ("resilience_wave_store", ".resilience-waves"),
    ("generated_files_store", ".generated"),
    ("observability_trace_store", ".traces"),
    ("budget_ledger_store", ".budget"),
    ("tool_audit_store", ".tool-audit"),
    ("file_cache_store", ".file-cache"),
    ("media_library_store", ".media"),
    ("scheduler_dlq_store", ".scheduler"),
    ("request_queue_store", ".request-queue"),
    ("frontend_mirror_store", ".backup-mirror"),
    ("resilience_policy_store", ".resilience-policy"),
    ("resilience_cost_store", ".resilience-cost"),
    ("resilience_optimizer_store", ".resilience-optimizer"),
    ("search_cache_store", ".search-cache"),
    ("browser_state_store", ".browser-audit"),
)
TEST_AGE_RECIPIENT = "age1fu59d59ghmr8x2t5dyzjs9xdcjgnakujp7mjy7cz2v7fq6vjqypskh4e62"
KEEP_MUTATION_CLASSES = [
    "authority-bootstrap",
    "formal-truth-failure",
    "security-event",
    "target-change",
]


class CutoverVerificationError(RuntimeError):
    """Raised when any Rust data-store cutover, refusal, persistence, or rollback check fails."""


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _executable_name(stem: str, *, windows: bool) -> str:
    return f"{stem}.exe" if windows else stem


def _load_source_context(version: str) -> dict[str, Any]:
    context_path = os.environ.get("DEEPSEEK_EVIDENCE_SOURCE_CONTEXT", "").strip()
    if context_path and Path(context_path).is_file():
        loaded = json.loads(Path(context_path).read_text(encoding="utf-8"))
        if isinstance(loaded, dict):
            return loaded
    if (PROJECT_ROOT / ".git").exists():
        return capture_source_context(
            PROJECT_ROOT,
            version,
            generator="scripts/verify_native_rust_store_cutover.py",
            schema_version=2,
        )
    return {
        "testedRevision": os.environ.get("GITHUB_SHA", ""),
        "sourceTreeDirty": False,
        "version": version,
    }


def _http_request(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    payload: Any | None = None,
    raw_body: bytes | None = None,
    timeout: float = 10.0,
) -> tuple[int, dict[str, str], str]:
    parsed = urlparse(url)
    if parsed.scheme != "http" or not parsed.hostname:
        raise ValueError(f"Unsupported HTTP URL: {url!r}")
    port = parsed.port or 80
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"

    req_headers: dict[str, str] = {"Host": "127.0.0.1"}
    if headers:
        req_headers.update(headers)
    body_bytes: bytes | None = raw_body
    if payload is not None:
        body_bytes = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        req_headers.setdefault("Content-Type", "application/json")
    if body_bytes is not None:
        req_headers.setdefault("Content-Length", str(len(body_bytes)))

    conn = http.client.HTTPConnection(parsed.hostname, port, timeout=timeout)
    try:
        conn.request(method, path, body=body_bytes, headers=req_headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        return int(resp.status), resp_headers, raw
    finally:
        conn.close()


@contextlib.contextmanager
def _mock_chat_upstream_server() -> Iterator[str]:
    """Serve a single-round SSE chat response to exercise native trace & budget writes."""

    class _Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self) -> None:  # noqa: N802
            try:
                content_length = int(self.headers.get("Content-Length", "0"))
            except ValueError:
                content_length = 0
            if content_length > 0:
                _ = self.rfile.read(content_length)
            chunk = {
                "id": "mock-cutover-chat-1",
                "model": "deepseek-v4-pro",
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": "Native Rust cutover chat response.",
                        },
                        "finish_reason": "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": 15,
                    "completion_tokens": 5,
                    "total_tokens": 20,
                },
            }
            sse_bytes = (
                f"data: {json.dumps(chunk, separators=(',', ':'))}\n\n"
                "data: [DONE]\n\n"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Content-Length", str(len(sse_bytes)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(sse_bytes)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            _ = format, args

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    server.daemon_threads = True
    thread = threading.Thread(
        target=server.serve_forever,
        kwargs={"poll_interval": 0.1},
        daemon=True,
    )
    thread.start()
    try:
        yield f"http://127.0.0.1:{int(server.server_address[1])}/chat/completions"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)


def _json_body(raw: str, *, context: str) -> dict[str, Any]:
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise CutoverVerificationError(f"{context}: expected JSON response, got {raw[:300]!r}") from exc
    if not isinstance(parsed, dict):
        raise CutoverVerificationError(f"{context}: expected JSON object, got {type(parsed).__name__}")
    return parsed


def _expect_status(
    status: int,
    expected: int,
    raw: str,
    *,
    context: str,
) -> dict[str, Any]:
    if status != expected:
        raise CutoverVerificationError(
            f"{context}: expected HTTP {expected}, got {status}: {raw[:400]}"
        )
    return _json_body(raw, context=context)


def _expect_json_list(
    status: int,
    expected: int,
    raw: str,
    *,
    context: str,
) -> list[Any]:
    if status != expected:
        raise CutoverVerificationError(
            f"{context}: expected HTTP {expected}, got {status}: {raw[:400]}"
        )
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise CutoverVerificationError(f"{context}: expected JSON response, got {raw[:300]!r}") from exc
    if not isinstance(parsed, list):
        raise CutoverVerificationError(f"{context}: expected JSON list, got {type(parsed).__name__}")
    return parsed


def _expect_write_refusal(
    base_url: str,
    auth_headers: dict[str, str],
    *,
    method: str,
    path: str,
    payload: Any | None,
    expected_code: str,
    context: str,
) -> None:
    status, _, raw = _http_request(
        f"{base_url}{path}",
        method=method,
        headers=auth_headers,
        payload=payload,
    )
    body = _expect_status(status, 409, raw, context=context)
    if body.get("code") != expected_code:
        raise CutoverVerificationError(
            f"{context}: expected error code {expected_code!r}, got {body!r}"
        )


def _stop_process(process: subprocess.Popen[str], *, windows: bool) -> None:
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


class GatewayProcess:
    """Manage a real `deepseek-gateway` process pinned to one runtime mode."""

    def __init__(
        self,
        *,
        gateway_bin: Path,
        static_dir: Path,
        runtime_root: Path,
        sys_temp_dir: Path,
        log_path: Path,
        runtime_mode: str,
        public_token: str,
        windows: bool,
        extra_env: dict[str, str] | None = None,
    ) -> None:
        self.gateway_bin = gateway_bin
        self.static_dir = static_dir
        self.runtime_root = runtime_root
        self.sys_temp_dir = sys_temp_dir
        self.log_path = log_path
        self.runtime_mode = runtime_mode
        self.public_token = public_token
        self.windows = windows
        self.extra_env = dict(extra_env or {})
        self.port = _free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._proc: subprocess.Popen[str] | None = None
        self._log_file: Any | None = None

    def __enter__(self) -> GatewayProcess:
        self.runtime_root.mkdir(parents=True, exist_ok=True)
        self.sys_temp_dir.mkdir(parents=True, exist_ok=True)
        self.log_path.parent.mkdir(parents=True, exist_ok=True)

        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("DEEPSEEK_") and k not in ("GO_CONTROL_ADDR", "AUTH_TOKEN")
        }
        env.update(
            {
                "GATEWAY_BIND_ADDR": f"127.0.0.1:{self.port}",
                "DEEPSEEK_INFRA_STATIC_DIR": str(self.static_dir),
                "DEEPSEEK_INFRA_ROOT": str(self.runtime_root),
                "DEEPSEEK_RUNTIME_MODE": self.runtime_mode,
                "AUTH_DISABLED": "false",
                "AUTH_TOKEN": self.public_token,
                "AUTH_ALLOWED_HOSTS": "",
                "HOST": "127.0.0.1",
                "TMPDIR": str(self.sys_temp_dir),
                "TMP": str(self.sys_temp_dir),
                "TEMP": str(self.sys_temp_dir),
            }
        )
        env.update(self.extra_env)
        creationflags = (
            getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
            if self.windows and os.name == "nt"
            else 0
        )
        self._log_file = self.log_path.open("w+", encoding="utf-8", errors="replace")
        self._proc = subprocess.Popen(
            [str(self.gateway_bin)],
            cwd=str(self.runtime_root),
            env=env,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            text=True,
            creationflags=creationflags,
        )

        deadline = time.monotonic() + 45.0
        while time.monotonic() < deadline:
            if self._proc.poll() is not None:
                self._log_file.flush()
                self._log_file.seek(0)
                raise CutoverVerificationError(
                    f"deepseek-gateway ({self.runtime_mode}) exited early "
                    f"({self._proc.returncode}):\n{self._log_file.read()[-2000:]}"
                )
            try:
                status, _, _ = _http_request(f"{self.base_url}/healthz", timeout=2.0)
                if status == 200:
                    return self
            except OSError:
                pass
            time.sleep(0.15)
        self.__exit__(None, None, None)
        raise CutoverVerificationError(
            f"deepseek-gateway ({self.runtime_mode}) did not become ready on {self.base_url}"
        )

    def __exit__(self, *_args: object) -> None:
        if self._proc is not None:
            _stop_process(self._proc, windows=self.windows)
            self._proc = None
        if self._log_file is not None:
            self._log_file.close()
            self._log_file = None


def _dir_inventory(root: Path) -> list[tuple[str, int, str]]:
    if not root.is_dir():
        return []
    entries: list[tuple[str, int, str]] = []
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if path.is_dir():
            entries.append((rel, 0, "dir"))
        elif path.is_file():
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            entries.append((rel, path.stat().st_size, digest))
    return entries


def _copy_and_verify_dir(source: Path, destination: Path) -> dict[str, Any]:
    if not source.is_dir():
        raise CutoverVerificationError(f"missing legacy store directory: {source}")
    expected = _dir_inventory(source)
    shutil.copytree(source, destination)
    actual = _dir_inventory(destination)
    if actual != expected:
        raise CutoverVerificationError(
            f"store copy mismatch for {source.name}: expected {len(expected)} entries, got {len(actual)}"
        )
    digest_blob = json.dumps(actual, separators=(",", ":")).encode("utf-8")
    return {
        "entries": len(actual),
        "entryDigest": hashlib.sha256(digest_blob).hexdigest(),
    }


def _build_skill_payload(skill_id: str, name: str) -> dict[str, Any]:
    return {
        "skillId": skill_id,
        "name": name,
        "description": f"{name} verification skill",
        "version": "1.0.0",
        "systemPrompt": f"Verify {skill_id} natively.",
        "inputSchema": {"type": "object", "properties": {}},
        "outputSchema": {"type": "object", "properties": {}},
        "allowedTools": [],
        "memoryPolicy": {"scope": "none", "read": False, "write": False},
        "artifactPolicy": {"autoSave": False, "types": []},
        "projectBinding": {"enabled": False},
        "disabled": False,
    }


def seed_legacy_stores(legacy_root: Path) -> dict[str, Any]:
    """Seed real legacy stores and exercise the historical writer denials in isolation."""
    result = workspace_json(
        """
import json, sys
from pathlib import Path
from scripts.verify_native_rust_store_cutover import seed_legacy_stores
print(json.dumps(seed_legacy_stores(Path(sys.argv[1]))))
""",
        [str(legacy_root.resolve())],
        data_root=legacy_root,
    )
    if not isinstance(result, dict) or result.get("mechanicalDenialsVerified") != len(SUPPORTED_DOMAINS):
        raise CutoverVerificationError("archived data-store fixture did not verify every writer denial")
    return result


def transfer_s0_stores(
    legacy_root: Path,
    runtime_root: Path,
    staging_dir: Path,
) -> dict[str, Any]:
    """Export, verify, pre-snapshot, import, and verify duplicate refusal for Rust stores."""
    staging_dir.mkdir(parents=True, exist_ok=True)
    runtime_root.mkdir(parents=True, exist_ok=True)
    s0_records: dict[str, Any] = {}
    core_records: dict[str, Any] = {}

    for store_id, rel_dir in S0_STORE_DIRS:
        src = legacy_root / rel_dir
        dest = runtime_root / rel_dir
        manifest_path = staging_dir / f"{store_id}.export.json"
        snapshot_dir = staging_dir / "snapshots" / store_id

        # Ensure an empty destination directory exists so `snapshot_store` captures an
        # empty directory tree and `rollback_store` can cleanly restore it.
        dest.mkdir(parents=True, exist_ok=True)
        exported = cutover.export_store(
            store_id,
            src,
            manifest_path,
            transfer_id=f"cutover-{store_id}-1",
            fence=True,
        )
        verified = cutover.verify_export(manifest_path, src)
        snap = cutover.snapshot_store(dest, snapshot_dir, fence=True)
        imported = cutover.import_store(manifest_path, src, dest, fence=True)

        try:
            cutover.import_store(manifest_path, src, dest, fence=True)
        except cutover.CutoverError:
            duplicate_refused = True
        else:
            raise CutoverVerificationError(
                f"{store_id}: duplicate import_store into non-empty destination was not refused"
            )

        s0_records[store_id] = {
            "relDir": rel_dir,
            "destinationDir": dest,
            "snapshotDir": snapshot_dir,
            "manifestPath": manifest_path,
            "exportDigest": str(exported["exportDigest"]),
            "entryDigest": str(imported["entryDigest"]),
            "entries": int(verified["entries"]),
            "preImportSnapshotEntries": len(snap["entries"]),
            "duplicateImportRefused": duplicate_refused,
        }

    for domain_id, rel_dir in CORE_STORE_DIRS:
        core_records[domain_id] = {
            "relDir": rel_dir,
            **_copy_and_verify_dir(legacy_root / rel_dir, runtime_root / rel_dir),
        }

    return {"s0Stores": s0_records, "coreStores": core_records}


def verify_rust_store_cutover(
    *,
    binaries_dir: Path,
    static_dir: Path,
    windows: bool,
) -> dict[str, Any]:
    """Run all 6 real-process verification phases for Rust data-store cutover and rollback."""
    resolved_bins = binaries_dir.resolve()
    resolved_static = static_dir.resolve()
    gateway_bin = resolved_bins / _executable_name("deepseek-gateway", windows=windows)
    if not gateway_bin.is_file():
        raise CutoverVerificationError(f"missing deepseek-gateway binary: {gateway_bin}")
    if not (resolved_static / "ui" / "index.html").is_file():
        raise CutoverVerificationError(
            f"missing built frontend static/ui/index.html under {resolved_static}"
        )

    version = (PROJECT_ROOT / "VERSION").read_text(encoding="utf-8").strip()
    public_token = secrets.token_hex(24)
    auth_headers = {"Authorization": f"Bearer {public_token}"}

    with tempfile.TemporaryDirectory(prefix="native-rust-cutover-", ignore_cleanup_errors=True) as tmp_str:
        scratch = Path(tmp_str).resolve()
        legacy_root = scratch / "legacy-python"
        runtime_root = scratch / "native-runtime"
        staging_dir = scratch / "cutover-staging"
        sys_temp_dir = scratch / "sys-temp"
        log_dir = scratch / "logs"

        # Phase 1: Legacy Python seeding + mechanical writer denial under python_disabled.
        seeded = seed_legacy_stores(legacy_root)

        # Phase 2: Fenced export/verify/snapshot/import + duplicate-import refusal.
        transferred = transfer_s0_stores(legacy_root, runtime_root, staging_dir)
        s0_records = transferred["s0Stores"]

        policies_dir = runtime_root / ".backup-policies"
        policies_dir.mkdir(parents=True, exist_ok=True)
        for pid, pol_doc in (
            (
                "pol-cont-1",
                {
                    "policyId": "pol-cont-1",
                    "name": "Continuity Policy",
                    "primaryTargetId": "managed-local",
                    "targetId": "managed-local",
                    "policyRevision": 2,
                },
            ),
            (
                seeded["rebalancePolicyId"],
                {
                    "policyId": seeded["rebalancePolicyId"],
                    "name": "Rebalance Policy",
                    "primaryTargetId": seeded["rebalanceSourceTarget"],
                    "targetId": seeded["rebalanceSourceTarget"],
                    "replication": {
                        "enabled": True,
                        "minFailureDomains": 2,
                        "targets": [
                            {"targetId": seeded["rebalanceSourceTarget"]},
                            {"targetId": seeded["rebalanceDestTarget"]},
                        ],
                    },
                },
            ),
            (
                seeded["retentionPolicyId"],
                {
                    "policyId": seeded["retentionPolicyId"],
                    "name": "Retention Policy",
                    "primaryTargetId": "managed-local",
                    "targetId": "managed-local",
                    "retentionPolicyId": seeded["retentionRuleId"],
                    "timezone": "UTC",
                },
            ),
            (
                seeded["runPolicyId"],
                {
                    "policyId": seeded["runPolicyId"],
                    "name": "Policy Run Cutover Policy",
                    "primaryTargetId": seeded["runTargetId"],
                    "targetId": seeded["runTargetId"],
                    "retentionPolicyId": seeded["retentionRuleId"],
                    "timezone": "UTC",
                    "frontendMirror": {"mode": "excluded"},
                    "scope": {
                        "mode": "full",
                        "coveragePolicy": "best-effort",
                        "includeExternalState": False,
                    },
                    "protection": {
                        "mode": "age-recipient",
                        "recipients": [TEST_AGE_RECIPIENT],
                    },
                },
            ),
        ):
            (policies_dir / f"{pid}.json").write_text(
                json.dumps(pol_doc, ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8",
            )
        targets_dir = runtime_root / ".backup-targets"
        targets_dir.mkdir(parents=True, exist_ok=True)
        for tid in (seeded["drainTargetLegacy"], seeded["drainTargetRust"], seeded["runTargetId"]):
            target_root_dir = scratch / f"target-store-{tid}"
            target_root_dir.mkdir(parents=True, exist_ok=True)
            nonce = f"nonce-{tid}"
            (target_root_dir / ".deepseek-infra-backup-target.json").write_text(
                json.dumps(
                    {
                        "schemaVersion": 1,
                        "targetId": tid,
                        "targetNonce": nonce,
                    },
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            (targets_dir / f"{tid}.json").write_text(
                json.dumps(
                    {
                        "targetId": tid,
                        "name": f"Drain Target {tid}",
                        "kind": "filesystem",
                        "path": str(target_root_dir),
                        "targetNonce": nonce,
                        "drainState": "active",
                    },
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
        for tid, fd_name in (
            (seeded["rebalanceSourceTarget"], "az-1"),
            (seeded["rebalanceDestTarget"], "az-2"),
        ):
            target_root_dir = scratch / f"target-store-{tid}"
            target_root_dir.mkdir(parents=True, exist_ok=True)
            nonce = f"nonce-{tid}"
            (target_root_dir / ".deepseek-infra-backup-target.json").write_text(
                json.dumps(
                    {
                        "schemaVersion": 1,
                        "targetId": tid,
                        "targetNonce": nonce,
                    },
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            (targets_dir / f"{tid}.json").write_text(
                json.dumps(
                    {
                        "targetId": tid,
                        "name": f"Rebalance Target {tid}",
                        "kind": "filesystem",
                        "path": str(target_root_dir),
                        "targetNonce": nonce,
                        "failureDomain": fd_name,
                        "drainState": "active",
                    },
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
        rep_src_root = scratch / f"target-store-{seeded['rebalanceSourceTarget']}"
        rep_payload = b"native-rebalance-payload-bytes\n"
        (rep_src_root / "backups").mkdir(parents=True, exist_ok=True)
        (rep_src_root / "backups" / "rep-1.dsibackup").write_bytes(rep_payload)
        receipt = {
            "backupId": seeded["rebalanceBackupId"],
            "filename": "rep-1.dsibackup",
            "size": len(rep_payload),
            "createdAt": "2026-11-09T00:00:00Z",
        }
        archived_receipt = run_source(
            """
import json, sys
from pathlib import Path
from deepseek_infra.infra.workspace.backup_catalog import append_receipt
append_receipt(Path(sys.argv[1]), json.loads(sys.argv[2]))
""",
            [str(rep_src_root), json.dumps(receipt)],
            data_root=rep_src_root,
        )
        if archived_receipt.returncode:
            raise CutoverVerificationError(f"archived rebalance receipt failed: {archived_receipt.stderr.strip()}")

        def open_gateway(
            name: str,
            mode: str,
            *,
            extra_env: dict[str, str] | None = None,
        ) -> GatewayProcess:
            return GatewayProcess(
                gateway_bin=gateway_bin,
                static_dir=resolved_static,
                runtime_root=runtime_root,
                sys_temp_dir=sys_temp_dir,
                log_path=log_dir / f"{name}.log",
                runtime_mode=mode,
                public_token=public_token,
                windows=windows,
                extra_env=extra_env,
            )

        # Phase 3: Boot under python_authoritative — unauth refusal, legacy reads, write refusals.
        with open_gateway("gateway-python-authoritative", "python_authoritative") as gw:
            s, _, raw = _http_request(f"{gw.base_url}/api/workspace/authority/retention/policy")
            _expect_status(s, 401, raw, context="unauthenticated retention policy read")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/authority/retention/policy",
                headers=auth_headers,
            )
            ret_body = _expect_status(s, 200, raw, context="python_authoritative retention read")
            if ret_body.get("minimumGenerations") != 6 or ret_body.get("checkpointInterval") != 5:
                raise CutoverVerificationError(f"legacy retention policy mismatch: {ret_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-catalog",
                headers=auth_headers,
            )
            cat_body = _expect_status(s, 200, raw, context="python_authoritative catalog read")
            backups = cat_body.get("backups")
            if not cat_body.get("chainValid") or not isinstance(backups, list) or len(backups) != 2:
                raise CutoverVerificationError(f"legacy backup catalog mismatch: {cat_body!r}")

            s, _, raw = _http_request(f"{gw.base_url}/api/memory", headers=auth_headers)
            mem_body = _expect_status(s, 200, raw, context="python_authoritative memory read")
            mem_ids = {item.get("id") for item in mem_body.get("memories", []) if isinstance(item, dict)}
            if seeded["memoryId"] not in mem_ids:
                raise CutoverVerificationError(f"legacy memory missing in Rust read: {mem_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/reminders",
                method="POST",
                headers=auth_headers,
                payload={"action": "list"},
            )
            rem_body = _expect_status(s, 200, raw, context="python_authoritative reminders list")
            rem_ids = {item.get("id") for item in rem_body.get("reminders", []) if isinstance(item, dict)}
            if seeded["reminderId"] not in rem_ids:
                raise CutoverVerificationError(f"legacy reminder missing in Rust read: {rem_body!r}")

            s, _, raw = _http_request(f"{gw.base_url}/api/workspace/projects", headers=auth_headers)
            proj_body = _expect_status(s, 200, raw, context="python_authoritative projects list")
            proj_ids = {item.get("id") for item in proj_body.get("projects", []) if isinstance(item, dict)}
            if seeded["projectId"] not in proj_ids:
                raise CutoverVerificationError(f"legacy project missing in Rust read: {proj_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/automation/{seeded['automationId']}",
                headers=auth_headers,
            )
            auto_body = _expect_status(s, 200, raw, context="python_authoritative automation read")
            if auto_body.get("automation", {}).get("enabled") is not True:
                raise CutoverVerificationError(f"legacy automation mismatch: {auto_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/status",
                headers=auth_headers,
            )
            dr_body = _expect_status(s, 200, raw, context="python_authoritative dr status read")
            dr_scope_match = dr_body.get("recoveryPoint", {}).get("backupId") == seeded["drBackupId"] or any(
                isinstance(scope, dict) and scope.get("recoveryPoint", {}).get("backupId") == seeded["drBackupId"]
                for scope in dr_body.get("scopes", [])
            )
            if dr_body.get("source") != "dr-evidence-ledger" or not dr_scope_match:
                raise CutoverVerificationError(f"legacy dr ledger read mismatch: {dr_body!r}")
            cache_health = dr_body.get("cache", {})
            if (
                cache_health.get("status") != "ok"
                or int(cache_health.get("entries", 0)) < 1
                or int(cache_health.get("pinnedEntries", 0)) < 1
            ):
                raise CutoverVerificationError(f"legacy component cache read mismatch: {dr_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/waves",
                headers=auth_headers,
            )
            waves_read = _expect_status(s, 200, raw, context="python_authoritative resilience waves read")
            if waves_read.get("schedule", {}).get("scheduleId") != seeded["waveScheduleId"]:
                raise CutoverVerificationError(f"legacy resilience waves mismatch: {waves_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/capacity-forecast",
                headers=auth_headers,
            )
            cap_read = _expect_status(s, 200, raw, context="python_authoritative resilience capacity forecast read")
            cap_targets = {
                item.get("targetId")
                for item in cap_read.get("targets", [])
                if isinstance(item, dict)
            }
            if "managed-local" not in cap_targets:
                raise CutoverVerificationError(f"legacy resilience capacity forecast mismatch: {cap_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/traces/{seeded['legacyTraceId']}",
                headers=auth_headers,
            )
            tr_read = _expect_status(s, 200, raw, context="python_authoritative trace detail read")
            if tr_read.get("trace", {}).get("traceId") != seeded["legacyTraceId"]:
                raise CutoverVerificationError(f"legacy trace read mismatch: {tr_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/traces/{seeded['legacyTraceId']}/export.json",
                headers=auth_headers,
            )
            tr_exp_read = _expect_status(s, 200, raw, context="python_authoritative trace export read")
            exp_schema = (tr_exp_read.get("_export") or {}).get("schemaVersion") or tr_exp_read.get("schemaVersion")
            if exp_schema != "trace-export.v1":
                raise CutoverVerificationError(f"legacy trace export mismatch: {tr_exp_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/budget",
                headers=auth_headers,
            )
            bud_read = _expect_status(s, 200, raw, context="python_authoritative budget read")
            bud_today = bud_read.get("budget", {}).get("today", {})
            if int(bud_today.get("promptTokens", 0)) < 100 or int(bud_today.get("modelCalls", 0)) < 1:
                raise CutoverVerificationError(f"legacy budget spend mismatch: {bud_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/tool-policy",
                headers=auth_headers,
            )
            tp_read = _expect_status(s, 200, raw, context="python_authoritative tool-policy audit read")
            audit_tools = {
                item.get("tool")
                for item in tp_read.get("audit", [])
                if isinstance(item, dict)
            }
            if seeded["legacyAuditTool"] not in audit_tools:
                raise CutoverVerificationError(f"legacy tool audit missing: {tp_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/file-reader",
                method="POST",
                headers=auth_headers,
                payload={"fileId": seeded["legacyFileId"]},
            )
            fr_read = _expect_status(s, 200, raw, context="python_authoritative file-reader legacy read")
            fr_text = "\n".join(
                str(chunk.get("text") or "")
                for chunk in fr_read.get("chunks", [])
                if isinstance(chunk, dict)
            )
            if "Legacy cached document content" not in fr_text:
                raise CutoverVerificationError(f"legacy file cache read mismatch: {fr_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/media",
                headers=auth_headers,
            )
            media_list = _expect_status(s, 200, raw, context="python_authoritative media list read")
            media_ids = {
                item.get("mediaId")
                for item in media_list.get("media", [])
                if isinstance(item, dict)
            }
            if seeded["legacyMediaId"] not in media_ids:
                raise CutoverVerificationError(f"legacy media item missing: {media_list!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/media/{seeded['legacyMediaId']}/segments",
                headers=auth_headers,
            )
            seg_read = _expect_status(s, 200, raw, context="python_authoritative media segments read")
            seg_texts = [
                str(item.get("text") or "")
                for item in seg_read.get("segments", [])
                if isinstance(item, dict)
            ]
            if not any("Legacy media caption" in text for text in seg_texts):
                raise CutoverVerificationError(f"legacy media segments mismatch: {seg_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/scheduler",
                headers=auth_headers,
            )
            sched_read = _expect_status(s, 200, raw, context="python_authoritative scheduler dlq read")
            dlq_ids = {
                item.get("id")
                for item in sched_read.get("deadLetters", [])
                if isinstance(item, dict)
            }
            sched_dlq = (
                sched_read.get("scheduler", {}).get("deadLetterQueue")
                or sched_read.get("scheduler", {}).get("dlq")
                or {}
            )
            if int(sched_dlq.get("count", 0)) < 1 or seeded["legacyDlqId"] not in dlq_ids:
                raise CutoverVerificationError(f"legacy scheduler dlq mismatch: {sched_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/gateway/status",
                headers=auth_headers,
            )
            gw_st_legacy = _expect_status(s, 200, raw, context="python_authoritative gateway status read")
            if gw_st_legacy.get("gateway", {}).get("requestQueue", {}).get("ported") is not False:
                raise CutoverVerificationError(
                    f"expected requestQueue ported=false under python_authoritative: {gw_st_legacy!r}"
                )

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-mirrors",
                headers=auth_headers,
            )
            _expect_status(s, 503, raw, context="python_authoritative frontend_mirror_store unmounted check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/optimizer",
                headers=auth_headers,
            )
            _expect_status(s, 200, raw, context="python_authoritative resilience optimizer read")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "list", "includeDisabled": True},
            )
            skills_body = _expect_status(s, 200, raw, context="python_authoritative skills list")
            skill_ids = {item.get("skillId") for item in skills_body.get("skills", []) if isinstance(item, dict)}
            if seeded["skillId"] not in skill_ids:
                raise CutoverVerificationError(f"legacy skill missing in Rust read: {skills_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/semantic-cache/status",
                headers=auth_headers,
            )
            sc_body = _expect_status(s, 200, raw, context="python_authoritative semantic cache read")
            sc_info = sc_body.get("semanticCache", {})
            if sc_info.get("items") != 1 or sc_info.get("hits") != 3:
                raise CutoverVerificationError(f"legacy semantic cache mismatch: {sc_body!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/rag/verify-citation",
                method="POST",
                headers=auth_headers,
                payload={
                    "itemId": seeded["ragMemoryItemId"],
                    "snippet": "Legacy Python seeded preference",
                },
            )
            rag_cit = _expect_status(s, 200, raw, context="python_authoritative local rag citation read")
            if rag_cit.get("citation", {}).get("grounded") is not True:
                raise CutoverVerificationError(f"legacy local rag item not grounded: {rag_cit!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/snapshot",
                headers=auth_headers,
            )
            res_snap = _expect_status(s, 200, raw, context="python_authoritative resilience snapshot read")
            if not isinstance(res_snap.get("score"), int) or int(res_snap.get("plannedActions", 0)) < 1:
                raise CutoverVerificationError(f"legacy resilience snapshot mismatch: {res_snap!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/journal",
                headers=auth_headers,
            )
            journal_list = _expect_json_list(s, 200, raw, context="python_authoritative resilience journal read")
            action_ids = {item.get("actionId") for item in journal_list if isinstance(item, dict)}
            if seeded["actionId"] not in action_ids:
                raise CutoverVerificationError(f"legacy action missing in resilience journal: {journal_list!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/exports/{seeded['exportId']}/download",
                headers=auth_headers,
            )
            if s != 200 or "Legacy Seeded Export" not in raw:
                raise CutoverVerificationError(f"legacy workspace export download mismatch: {s} {raw[:300]!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements",
                headers=auth_headers,
            )
            retire_list = _expect_status(s, 200, raw, context="python_authoritative backup retirements list")
            retire_ids = {item.get("jobId") for item in retire_list.get("jobs", []) if isinstance(item, dict)}
            if seeded["retirementJobId"] not in retire_ids:
                raise CutoverVerificationError(f"legacy retirement job missing: {retire_list!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements/{seeded['retirementJobId']}",
                headers=auth_headers,
            )
            retire_one = _expect_status(s, 200, raw, context="python_authoritative backup retirement get")
            if retire_one.get("policyId") != "pol-legacy-1" or retire_one.get("phase") != "requested":
                raise CutoverVerificationError(f"legacy retirement job mismatch: {retire_one!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['continuityPolicyId']}/continuity",
                headers=auth_headers,
            )
            cont_read = _expect_status(s, 200, raw, context="python_authoritative continuity read")
            if cont_read.get("policyRevision") != 2 or cont_read.get("failoverEpoch") != 1:
                raise CutoverVerificationError(f"legacy continuity state mismatch: {cont_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-targets/{seeded['drainTargetLegacy']}/drain",
                headers=auth_headers,
            )
            drain_read = _expect_status(s, 200, raw, context="python_authoritative backup drain read")
            if (
                drain_read.get("drainId") != seeded["drainJobIdLegacy"]
                or drain_read.get("phase") != "draining"
            ):
                raise CutoverVerificationError(f"legacy drain job mismatch: {drain_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/restores",
                headers=auth_headers,
            )
            restores_read = _expect_status(s, 200, raw, context="python_authoritative restores list")
            restore_ids = {
                item.get("restoreId")
                for item in restores_read.get("restores", [])
                if isinstance(item, dict)
            }
            if seeded["restoreLegacyId"] not in restore_ids:
                raise CutoverVerificationError(f"legacy restore plan missing: {restores_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/drills/{seeded['restoreLegacyId']}",
                headers=auth_headers,
            )
            drill_read = _expect_status(s, 200, raw, context="python_authoritative dr drill read")
            if drill_read.get("result") != "success":
                raise CutoverVerificationError(f"legacy dr drill result mismatch: {drill_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-rebalances?policyId={seeded['rebalancePolicyId']}",
                headers=auth_headers,
            )
            reb_read = _expect_status(s, 200, raw, context="python_authoritative backup rebalances list")
            reb_ids = {
                item.get("jobId")
                for item in reb_read.get("rebalances", [])
                if isinstance(item, dict)
            }
            if seeded["rebalanceLegacyJobId"] not in reb_ids:
                raise CutoverVerificationError(f"legacy rebalance job missing: {reb_read!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/retention/preview",
                method="POST",
                headers=auth_headers,
                payload={"policyId": seeded["retentionPolicyId"]},
            )
            ret_preview_legacy = _expect_status(s, 200, raw, context="python_authoritative retention preview")
            if not str(ret_preview_legacy.get("retentionRunId") or ""):
                raise CutoverVerificationError(f"legacy retention preview mismatch: {ret_preview_legacy!r}")

            rust_skill_payload = _build_skill_payload("skill-rust-1", "Native Rust Skill")

            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/authority/retention/policy",
                payload={"minimumGenerations": 99},
                expected_code="NATIVE_AUTHORITY_RETENTION_WRITE_NOT_OWNED",
                context="python_authoritative authority_retention_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/backup-catalog/bk-legacy-2/pin",
                payload=None,
                expected_code="NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED",
                context="python_authoritative backup_catalog_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/memory",
                payload={
                    "action": "add",
                    "content": "Refused write under python_authoritative",
                    "category": "fact",
                    "scope": "global",
                },
                expected_code="NATIVE_MEMORY_WRITE_NOT_OWNED",
                context="python_authoritative memory_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/reminders",
                payload={
                    "action": "create",
                    "title": "Refused Reminder",
                    "dueAt": "2030-02-01T00:00:00Z",
                },
                expected_code="NATIVE_REMINDERS_WRITE_NOT_OWNED",
                context="python_authoritative reminders_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/projects",
                payload={"name": "Refused Project"},
                expected_code="NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED",
                context="python_authoritative project_metadata_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="PATCH",
                path=f"/api/automation/{seeded['automationId']}",
                payload={"enabled": False},
                expected_code="NATIVE_AUTOMATION_WRITE_NOT_OWNED",
                context="python_authoritative automation_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/disaster-recovery/audit",
                payload={"targetId": "managed-local"},
                expected_code="NATIVE_BACKUP_DR_LEDGER_WRITE_NOT_OWNED",
                context="python_authoritative backup_dr_ledger_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/skills",
                payload={"action": "create", "skill": rust_skill_payload},
                expected_code="NATIVE_SKILLS_WRITE_NOT_OWNED",
                context="python_authoritative skills_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/semantic-cache",
                payload={"action": "clear"},
                expected_code="NATIVE_SEMANTIC_CACHE_WRITE_NOT_OWNED",
                context="python_authoritative semantic_cache_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/rag/reindex",
                payload={"action": "rebuild"},
                expected_code="NATIVE_LOCAL_RAG_WRITE_NOT_OWNED",
                context="python_authoritative local_rag_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/resilience/assess",
                payload={},
                expected_code="NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED",
                context="python_authoritative resilience assess write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/resilience/plan",
                payload={"probe": False, "materialize": True},
                expected_code="NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED",
                context="python_authoritative resilience plan write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/exports",
                payload={"kind": "conversation", "format": "json", "conversation": {"title": "Refused", "messages": []}},
                expected_code="NATIVE_GENERATED_FILES_WRITE_NOT_OWNED",
                context="python_authoritative generated_files_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/backup-retirements",
                payload={"policyId": "pol-rust-1", "backupId": "bk-rust-1", "targetId": "managed-local"},
                expected_code="NATIVE_BACKUP_RETIREMENT_WRITE_NOT_OWNED",
                context="python_authoritative backup_retirement_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path=f"/api/workspace/backup-policies/{seeded['continuityPolicyId']}/promote-primary",
                payload={"targetId": "managed-local", "expectedPolicyRevision": 2, "expectedFailoverEpoch": 1},
                expected_code="NATIVE_BACKUP_WRITE_CONTINUITY_WRITE_NOT_OWNED",
                context="python_authoritative backup_write_continuity_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path=f"/api/workspace/backup-targets/{seeded['drainTargetRust']}/drain",
                payload={"reason": "blocked-drain"},
                expected_code="NATIVE_BACKUP_DRAIN_WRITE_NOT_OWNED",
                context="python_authoritative backup_drain_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/disaster-recovery/drills/run",
                payload={"targetId": "managed-local"},
                expected_code="NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED",
                context="python_authoritative restore_staging_store drill write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/backups",
                payload={"mode": "full", "coveragePolicy": "best-effort"},
                expected_code="NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED",
                context="python_authoritative restore_staging_store backup session refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/backup-rebalances",
                payload={"policyId": seeded["rebalancePolicyId"]},
                expected_code="NATIVE_BACKUP_REPLICATION_WRITE_NOT_OWNED",
                context="python_authoritative backup_replication_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/retention/apply",
                payload={"policyId": seeded["retentionPolicyId"], "dryRun": True},
                expected_code="NATIVE_BACKUP_RETENTION_WRITE_NOT_OWNED",
                context="python_authoritative backup_retention_store write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path=f"/api/workspace/backup-policies/{seeded['runPolicyId']}/run",
                payload={},
                expected_code="NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED",
                context="python_authoritative backup policy run write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/restores/from-target",
                payload={"targetId": seeded["runTargetId"], "backupId": "bk-legacy-1"},
                expected_code="NATIVE_RESTORE_STAGING_STORE_WRITE_NOT_OWNED",
                context="python_authoritative remote restore from-target write refusal",
            )
            _expect_write_refusal(
                gw.base_url,
                auth_headers,
                method="POST",
                path="/api/workspace/resilience/waves/admit",
                payload={"scheduleId": seeded["waveScheduleId"]},
                expected_code="NATIVE_RESILIENCE_STORE_WRITE_NOT_OWNED",
                context="python_authoritative resilience wave admit write refusal",
            )

        # Phase 4: Boot under python_disabled — authoritative Rust public mutations across all 32 stores.
        with (
            _mock_chat_upstream_server() as mock_chat_url,
            open_gateway(
                "gateway-python-disabled-write",
                "python_disabled",
                extra_env={"DEEPSEEK_API_URL": mock_chat_url},
            ) as gw,
        ):
            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/authority/retention/policy",
                method="POST",
                headers=auth_headers,
                payload={
                    "minimumGenerations": 9,
                    "minimumAgeDays": 21,
                    "checkpointInterval": 7,
                    "keepMutationClasses": KEEP_MUTATION_CLASSES,
                },
            )
            ret_written = _expect_status(s, 200, raw, context="python_disabled retention update")
            if ret_written.get("minimumGenerations") != 9 or ret_written.get("checkpointInterval") != 7:
                raise CutoverVerificationError(f"retention update mismatch: {ret_written!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-catalog/bk-legacy-2/pin",
                method="POST",
                headers=auth_headers,
            )
            pin2 = _expect_status(s, 200, raw, context="python_disabled catalog pin bk-legacy-2")
            if pin2.get("pinned") is not True:
                raise CutoverVerificationError(f"pin bk-legacy-2 mismatch: {pin2!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-catalog/bk-legacy-1/pin",
                method="DELETE",
                headers=auth_headers,
            )
            unpin1 = _expect_status(s, 200, raw, context="python_disabled catalog unpin bk-legacy-1")
            if unpin1.get("pinned") is not False:
                raise CutoverVerificationError(f"unpin bk-legacy-1 mismatch: {unpin1!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/memory",
                method="POST",
                headers=auth_headers,
                payload={
                    "action": "add",
                    "content": "Native Rust memory after cutover",
                    "category": "fact",
                    "scope": "global",
                },
            )
            mem_created = _expect_status(s, 200, raw, context="python_disabled memory add")
            rust_mem_id = str(mem_created.get("memory", {}).get("id") or "")
            if not rust_mem_id:
                raise CutoverVerificationError(f"memory add missing id: {mem_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/reminders",
                method="POST",
                headers=auth_headers,
                payload={
                    "action": "create",
                    "title": "Native Rust Reminder",
                    "content": "Created post-cutover",
                    "dueAt": "2031-03-01T10:00:00Z",
                },
            )
            rem_created = _expect_status(s, 200, raw, context="python_disabled reminder create")
            rust_rem_id = str(rem_created.get("reminder", {}).get("id") or "")
            if not rust_rem_id:
                raise CutoverVerificationError(f"reminder create missing id: {rem_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/projects",
                method="POST",
                headers=auth_headers,
                payload={"name": "Native Rust Project"},
            )
            proj_created = _expect_status(s, 200, raw, context="python_disabled project create")
            rust_proj_id = str(proj_created.get("project", {}).get("id") or "")
            if not rust_proj_id:
                raise CutoverVerificationError(f"project create missing id: {proj_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/projects/{seeded['projectId']}",
                method="PATCH",
                headers=auth_headers,
                payload={"name": "Legacy Project Renamed By Rust"},
            )
            proj_patched = _expect_status(s, 200, raw, context="python_disabled project patch")
            if proj_patched.get("project", {}).get("name") != "Legacy Project Renamed By Rust":
                raise CutoverVerificationError(f"project rename mismatch: {proj_patched!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/automation/{seeded['automationId']}",
                method="PATCH",
                headers=auth_headers,
                payload={"enabled": False},
            )
            auto_patched = _expect_status(s, 200, raw, context="python_disabled automation patch")
            if auto_patched.get("automation", {}).get("enabled") is not False:
                raise CutoverVerificationError(f"automation patch mismatch: {auto_patched!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/audit",
                method="POST",
                headers=auth_headers,
                payload={"targetId": "managed-local"},
            )
            dr_audit = _expect_status(s, 200, raw, context="python_disabled dr ledger audit")
            dr_audit_id = str(dr_audit.get("auditId") or "")
            if not dr_audit_id or dr_audit.get("targetId") != "managed-local":
                raise CutoverVerificationError(f"dr audit response mismatch: {dr_audit!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "create", "skill": rust_skill_payload},
            )
            skill_created = _expect_status(s, 200, raw, context="python_disabled skill create")
            if skill_created.get("skill", {}).get("skillId") != "skill-rust-1":
                raise CutoverVerificationError(f"skill create mismatch: {skill_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/semantic-cache",
                method="POST",
                headers=auth_headers,
                payload={"action": "clear"},
            )
            sc_cleared = _expect_status(s, 200, raw, context="python_disabled semantic cache clear")
            if sc_cleared.get("ok") is not True or sc_cleared.get("semanticCache", {}).get("items") != 0:
                raise CutoverVerificationError(f"semantic cache clear mismatch: {sc_cleared!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/rag/reindex",
                method="POST",
                headers=auth_headers,
                payload={"action": "rebuild"},
            )
            rag_reindexed = _expect_status(s, 200, raw, context="python_disabled local rag reindex")
            if rag_reindexed.get("ok") is not True or int(rag_reindexed.get("memories", 0)) < 2:
                raise CutoverVerificationError(f"local rag reindex mismatch: {rag_reindexed!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/assess",
                method="POST",
                headers=auth_headers,
                payload={"probe": False},
            )
            res_assess = _expect_status(s, 200, raw, context="python_disabled resilience assess")
            risk_digest = str(res_assess.get("riskSnapshot", {}).get("riskDigest") or "")
            if not risk_digest or not res_assess.get("resilienceScore", {}).get("generatedAt"):
                raise CutoverVerificationError(f"resilience assess mismatch: {res_assess!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/plan",
                method="POST",
                headers=auth_headers,
                payload={"probe": False, "materialize": True},
            )
            res_plan = _expect_status(s, 200, raw, context="python_disabled resilience plan")
            plan_id = str(res_plan.get("planId") or "")
            plan_digest = str(res_plan.get("planDigest") or "")
            if not plan_id or not plan_digest:
                raise CutoverVerificationError(f"resilience plan mismatch: {res_plan!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/exports",
                method="POST",
                headers=auth_headers,
                payload={
                    "kind": "conversation",
                    "format": "json",
                    "conversation": {
                        "title": "Native Rust Export",
                        "messages": [{"role": "user", "content": "native-export-body"}],
                    },
                },
            )
            exp_created = _expect_status(s, 200, raw, context="python_disabled workspace export create")
            rust_export_id = str(exp_created.get("export", {}).get("exportId") or "")
            if exp_created.get("ok") is not True or not rust_export_id:
                raise CutoverVerificationError(f"workspace export create mismatch: {exp_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements",
                method="POST",
                headers=auth_headers,
                payload={
                    "policyId": "pol-rust-1",
                    "backupId": "bk-rust-1",
                    "targetId": "managed-local",
                    "reason": "rust-cutover-verify",
                },
            )
            retire_created = _expect_status(s, 200, raw, context="python_disabled backup retirement create")
            rust_retire_job_id = str(retire_created.get("jobId") or "")
            if not rust_retire_job_id or retire_created.get("phase") != "requested":
                raise CutoverVerificationError(f"backup retirement create mismatch: {retire_created!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['continuityPolicyId']}/promote-primary",
                method="POST",
                headers=auth_headers,
                payload={"targetId": "managed-local", "expectedPolicyRevision": 2, "expectedFailoverEpoch": 99},
            )
            _expect_status(s, 412, raw, context="python_disabled continuity CAS mismatch refusal")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['continuityPolicyId']}/promote-primary",
                method="POST",
                headers=auth_headers,
                payload={"targetId": "managed-local", "expectedPolicyRevision": 2, "expectedFailoverEpoch": 1},
            )
            cont_promoted = _expect_status(s, 200, raw, context="python_disabled continuity promote-primary")
            if (
                cont_promoted.get("status") != "promoted"
                or cont_promoted.get("policyRevision") != 3
                or cont_promoted.get("failoverEpoch") != 2
            ):
                raise CutoverVerificationError(f"continuity promotion mismatch: {cont_promoted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-targets/{seeded['drainTargetRust']}/drain",
                method="POST",
                headers=auth_headers,
                payload={"reason": "rust-drain-verify"},
            )
            drain_started = _expect_status(s, 200, raw, context="python_disabled backup drain start")
            rust_drain_id = str(drain_started.get("drainId") or "")
            if (
                not rust_drain_id
                or drain_started.get("phase") != "draining"
                or drain_started.get("reason") != "rust-drain-verify"
            ):
                raise CutoverVerificationError(f"backup drain start mismatch: {drain_started!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/drills/run",
                method="POST",
                headers=auth_headers,
                payload={"targetId": "managed-local", "backupId": "bk-legacy-1"},
            )
            drill_ran = _expect_status(s, 200, raw, context="python_disabled restore_staging_store drill run")
            rust_drill_id = str(drill_ran.get("drillId") or "")
            if (
                drill_ran.get("status") != "success"
                or not rust_drill_id.startswith("drill_")
                or drill_ran.get("proof", {}).get("schema") != "dr-readiness-proof-v1"
                or drill_ran.get("proof", {}).get("cleanupCompleted") is not True
            ):
                raise CutoverVerificationError(f"dr drill run mismatch: {drill_ran!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-rebalances",
                method="POST",
                headers=auth_headers,
                payload={"policyId": seeded["rebalancePolicyId"]},
            )
            reb_ran = _expect_status(s, 200, raw, context="python_disabled backup rebalance trigger")
            if reb_ran.get("status") != "completed" or int(reb_ran.get("jobsCreated", 0)) < 1:
                raise CutoverVerificationError(f"backup rebalance trigger mismatch: {reb_ran!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-rebalances?policyId={seeded['rebalancePolicyId']}",
                headers=auth_headers,
            )
            reb_after_write = _expect_status(s, 200, raw, context="python_disabled backup rebalance list")
            rust_reb_jobs = [
                item
                for item in reb_after_write.get("rebalances", [])
                if isinstance(item, dict) and item.get("jobId") != seeded["rebalanceLegacyJobId"]
            ]
            if (
                len(rust_reb_jobs) != 1
                or rust_reb_jobs[0].get("phase") != "complete"
                or rust_reb_jobs[0].get("destTargetId") != seeded["rebalanceDestTarget"]
                or int(rust_reb_jobs[0].get("bytesTransferred", 0)) <= 0
            ):
                raise CutoverVerificationError(f"backup rebalance job mismatch: {reb_after_write!r}")
            rust_rebalance_job_id = str(rust_reb_jobs[0]["jobId"])

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/retention/preview",
                method="POST",
                headers=auth_headers,
                payload={"policyId": seeded["retentionPolicyId"]},
            )
            ret_preview = _expect_status(s, 200, raw, context="python_disabled retention preview")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/retention/apply",
                method="POST",
                headers=auth_headers,
                payload={
                    "policyId": seeded["retentionPolicyId"],
                    "dryRun": False,
                    "preview": ret_preview,
                },
            )
            ret_applied = _expect_status(s, 200, raw, context="python_disabled retention apply")
            rust_retention_run_id = str(ret_applied.get("applied", {}).get("retentionRunId") or "")
            if not rust_retention_run_id or ret_applied.get("applied", {}).get("trashed") != []:
                raise CutoverVerificationError(f"retention apply mismatch: {ret_applied!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['runPolicyId']}/run",
                method="POST",
                headers=auth_headers,
                payload={},
                timeout=30.0,
            )
            run_res = _expect_status(s, 200, raw, context="python_disabled backup policy run")
            rust_run_id = str(run_res.get("runId") or "")
            rust_run_backup_id = str(run_res.get("backupId") or "")
            if (
                not rust_run_id
                or run_res.get("phase") != "complete"
                or not rust_run_backup_id.startswith("bk_pol_")
                or run_res.get("storageProtocol") != "object-set-v1"
                or int(run_res.get("size", 0)) <= 0
            ):
                raise CutoverVerificationError(f"backup policy run mismatch: {run_res!r}")

            run_plan_files = list((runtime_root / ".backup-run-plans" / seeded["runPolicyId"]).glob("*.json"))
            if len(run_plan_files) < 2:
                raise CutoverVerificationError(
                    f"expected seeded + rust run plans in .backup-run-plans/{seeded['runPolicyId']}, got {run_plan_files!r}"
                )

            idx_conn = sqlite3.connect(str(runtime_root / ".backup-index" / "index.sqlite3"))
            try:
                indexed_backups = {
                    str(row[0])
                    for row in idx_conn.execute("SELECT backup_id FROM committed_snapshots").fetchall()
                }
            finally:
                idx_conn.close()
            if (
                seeded["legacyIndexBackupId"] not in indexed_backups
                or rust_run_backup_id not in indexed_backups
            ):
                raise CutoverVerificationError(
                    f"backup index missing legacy or rust backup: {indexed_backups!r}"
                )

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/restores/from-target",
                method="POST",
                headers=auth_headers,
                payload={"targetId": seeded["runTargetId"], "backupId": rust_run_backup_id},
            )
            remote_restore_res = _expect_status(
                s,
                200,
                raw,
                context="python_disabled remote restore from-target",
            )
            rust_remote_restore_id = str(remote_restore_res.get("restoreId") or "")
            if not rust_remote_restore_id:
                raise CutoverVerificationError(
                    f"remote restore from-target missing restoreId: {remote_restore_res!r}"
                )

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/coordination-plan",
                method="POST",
                headers=auth_headers,
                payload={"probe": False},
            )
            coord_res = _expect_status(s, 200, raw, context="python_disabled resilience coordination plan")
            if not coord_res.get("riskDigest"):
                raise CutoverVerificationError(f"resilience coordination plan mismatch: {coord_res!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/chat",
                method="POST",
                headers=auth_headers,
                payload={
                    "model": "deepseek-v4-pro",
                    "apiKey": "mock-cutover-key",
                    "stream": True,
                    "cascade": False,
                    "thinkingEnabled": False,
                    "searchEnabled": False,
                    "messages": [{"role": "user", "content": "Write trace and budget natively"}],
                },
                timeout=20.0,
            )
            if s != 200:
                raise CutoverVerificationError(f"python_disabled chat write failed: {s} {raw[:400]!r}")
            chat_done_events = [
                json.loads(line)
                for line in raw.splitlines()
                if line.strip() and json.loads(line).get("type") == "done"
            ]
            if not chat_done_events:
                raise CutoverVerificationError(f"python_disabled chat missing done event: {raw[:400]!r}")
            rust_trace_id = str((chat_done_events[-1].get("diagnostics") or {}).get("traceId") or "")
            if not rust_trace_id:
                raise CutoverVerificationError(f"python_disabled chat missing diagnostics.traceId: {chat_done_events[-1]!r}")

            boundary = "----DeepSeekCutoverBoundary"
            multipart_body = (
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="file"; filename="rust-cutover.txt"\r\n'
                "Content-Type: text/plain\r\n\r\n"
                "Native Rust uploaded file content\n"
                f"\r\n--{boundary}--\r\n"
            ).encode("utf-8")
            s, _, raw = _http_request(
                f"{gw.base_url}/api/file-text",
                method="POST",
                headers={
                    **auth_headers,
                    "Content-Type": f"multipart/form-data; boundary={boundary}",
                },
                raw_body=multipart_body,
            )
            upload_res = _expect_status(s, 200, raw, context="python_disabled file-text multipart upload")
            upload_files = upload_res.get("files") if isinstance(upload_res.get("files"), list) else []
            first_upload = upload_files[0] if upload_files and isinstance(upload_files[0], dict) else {}
            rust_file_id = str(
                first_upload.get("fileId")
                or first_upload.get("id")
                or (upload_res.get("file") or {}).get("fileId")
                or (upload_res.get("file") or {}).get("id")
                or ""
            )
            if not rust_file_id:
                raise CutoverVerificationError(f"file-text upload missing files[0].fileId: {upload_res!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-mirrors",
                headers=auth_headers,
            )
            mirrors_res = _expect_status(s, 200, raw, context="python_disabled backup mirrors list")
            if not isinstance(mirrors_res.get("mirrors"), list):
                raise CutoverVerificationError(f"backup mirrors list mismatch: {mirrors_res!r}")

        # Phase 5: Restart deepseek-gateway and verify all 40 Rust store mutations persisted + delete paths.
        with open_gateway("gateway-python-disabled-restart", "python_disabled") as gw:
            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/authority/retention/policy",
                headers=auth_headers,
            )
            ret_persisted = _expect_status(s, 200, raw, context="restart retention read")
            if (
                ret_persisted.get("minimumGenerations") != 9
                or ret_persisted.get("minimumAgeDays") != 21
                or ret_persisted.get("checkpointInterval") != 7
            ):
                raise CutoverVerificationError(f"retention policy did not persist: {ret_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-catalog",
                headers=auth_headers,
            )
            cat_persisted = _expect_status(s, 200, raw, context="restart catalog read")
            if not cat_persisted.get("chainValid"):
                raise CutoverVerificationError(f"catalog chain invalid after restart: {cat_persisted!r}")
            by_id = {
                str(entry.get("backupId")): bool(entry.get("pinned"))
                for entry in cat_persisted.get("backups", [])
                if isinstance(entry, dict)
            }
            if by_id.get("bk-legacy-2") is not True or by_id.get("bk-legacy-1") is not False:
                raise CutoverVerificationError(f"catalog pins did not persist: {by_id!r}")

            s, _, raw = _http_request(f"{gw.base_url}/api/memory", headers=auth_headers)
            mem_persisted = _expect_status(s, 200, raw, context="restart memory read")
            mem_ids = {item.get("id") for item in mem_persisted.get("memories", []) if isinstance(item, dict)}
            if seeded["memoryId"] not in mem_ids or rust_mem_id not in mem_ids:
                raise CutoverVerificationError(f"memory items did not persist: {mem_ids!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/rag/verify-citation",
                method="POST",
                headers=auth_headers,
                payload={
                    "itemId": f"memory:{rust_mem_id}",
                    "snippet": "Native Rust memory after cutover",
                },
            )
            rag_persisted = _expect_status(s, 200, raw, context="restart local rag citation read")
            if rag_persisted.get("citation", {}).get("grounded") is not True:
                raise CutoverVerificationError(f"reindexed Rust memory not grounded after restart: {rag_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/memory/{rust_mem_id}",
                method="DELETE",
                headers=auth_headers,
            )
            mem_deleted = _expect_status(s, 200, raw, context="restart memory delete")
            if mem_deleted.get("deleted") != 1:
                raise CutoverVerificationError(f"memory delete mismatch: {mem_deleted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/reminders",
                method="POST",
                headers=auth_headers,
                payload={"action": "list"},
            )
            rem_persisted = _expect_status(s, 200, raw, context="restart reminder read")
            rem_ids = {item.get("id") for item in rem_persisted.get("reminders", []) if isinstance(item, dict)}
            if seeded["reminderId"] not in rem_ids or rust_rem_id not in rem_ids:
                raise CutoverVerificationError(f"reminders did not persist: {rem_ids!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/reminders",
                method="POST",
                headers=auth_headers,
                payload={"action": "delete", "id": rust_rem_id},
            )
            rem_deleted = _expect_status(s, 200, raw, context="restart reminder delete")
            if rem_deleted.get("deleted") != 1:
                raise CutoverVerificationError(f"reminder delete mismatch: {rem_deleted!r}")

            s, _, raw = _http_request(f"{gw.base_url}/api/workspace/projects", headers=auth_headers)
            proj_persisted = _expect_status(s, 200, raw, context="restart project list")
            proj_names = {
                str(item.get("id")): str(item.get("name"))
                for item in proj_persisted.get("projects", [])
                if isinstance(item, dict)
            }
            if (
                rust_proj_id not in proj_names
                or proj_names.get(seeded["projectId"]) != "Legacy Project Renamed By Rust"
            ):
                raise CutoverVerificationError(f"projects did not persist: {proj_names!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/automation/{seeded['automationId']}",
                headers=auth_headers,
            )
            auto_persisted = _expect_status(s, 200, raw, context="restart automation read")
            if auto_persisted.get("automation", {}).get("enabled") is not False:
                raise CutoverVerificationError(f"automation patch did not persist: {auto_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/automation/{seeded['automationId']}",
                method="DELETE",
                headers=auth_headers,
            )
            auto_deleted = _expect_status(s, 200, raw, context="restart automation delete")
            if auto_deleted.get("deleted") != 1:
                raise CutoverVerificationError(f"automation delete mismatch: {auto_deleted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/audit/{dr_audit_id}/resume",
                method="POST",
                headers=auth_headers,
            )
            dr_resumed = _expect_status(s, 200, raw, context="restart dr audit resume")
            if dr_resumed.get("auditId") != dr_audit_id or dr_resumed.get("phase") != "completed":
                raise CutoverVerificationError(f"dr audit did not persist across restart: {dr_resumed!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "get", "skillId": "skill-rust-1"},
            )
            skill_persisted = _expect_status(s, 200, raw, context="restart skill get")
            if skill_persisted.get("skill", {}).get("skillId") != "skill-rust-1":
                raise CutoverVerificationError(f"skill did not persist across restart: {skill_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "delete", "skillId": "skill-rust-1"},
            )
            skill_deleted = _expect_status(s, 200, raw, context="restart skill delete")
            if skill_deleted.get("ok") is not True:
                raise CutoverVerificationError(f"skill delete mismatch: {skill_deleted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/semantic-cache/status",
                headers=auth_headers,
            )
            sc_persisted = _expect_status(s, 200, raw, context="restart semantic cache status")
            if sc_persisted.get("semanticCache", {}).get("items") != 0:
                raise CutoverVerificationError(f"semantic cache clear did not persist: {sc_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/snapshot",
                headers=auth_headers,
            )
            res_persisted = _expect_status(s, 200, raw, context="restart resilience snapshot")
            if int(res_persisted.get("plannedActions", 0)) < 1:
                raise CutoverVerificationError(f"resilience snapshot mismatch on restart: {res_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/journal",
                headers=auth_headers,
            )
            res_journal_persisted = _expect_json_list(s, 200, raw, context="restart resilience journal read")
            persisted_action_ids = {item.get("actionId") for item in res_journal_persisted if isinstance(item, dict)}
            if seeded["actionId"] not in persisted_action_ids:
                raise CutoverVerificationError(f"resilience journal did not persist: {res_journal_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/exports/{rust_export_id}/download",
                headers=auth_headers,
            )
            if s != 200 or "Native Rust Export" not in raw:
                raise CutoverVerificationError(f"workspace export did not persist across restart: {s} {raw[:300]!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements/{rust_retire_job_id}",
                headers=auth_headers,
            )
            retire_persisted = _expect_status(s, 200, raw, context="restart backup retirement get")
            if retire_persisted.get("reason") != "rust-cutover-verify" or retire_persisted.get("phase") != "requested":
                raise CutoverVerificationError(f"backup retirement did not persist across restart: {retire_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['continuityPolicyId']}/continuity",
                headers=auth_headers,
            )
            cont_persisted = _expect_status(s, 200, raw, context="restart continuity read")
            if cont_persisted.get("policyRevision") != 3 or cont_persisted.get("failoverEpoch") != 2:
                raise CutoverVerificationError(f"continuity promotion did not persist across restart: {cont_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-targets/{seeded['drainTargetRust']}/drain",
                headers=auth_headers,
            )
            drain_persisted = _expect_status(s, 200, raw, context="restart backup drain read")
            if drain_persisted.get("drainId") != rust_drain_id or drain_persisted.get("phase") != "draining":
                raise CutoverVerificationError(f"backup drain did not persist across restart: {drain_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-targets/{seeded['drainTargetRust']}/drain/cancel",
                method="POST",
                headers=auth_headers,
                payload={"reason": "operator-verify-cancel"},
            )
            drain_cancelled = _expect_status(s, 200, raw, context="restart backup drain cancel")
            if drain_cancelled.get("phase") != "cancelled":
                raise CutoverVerificationError(f"backup drain cancel mismatch: {drain_cancelled!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/restores",
                headers=auth_headers,
            )
            restores_persisted = _expect_status(s, 200, raw, context="restart restores list")
            restore_ids_persisted = {
                item.get("restoreId")
                for item in restores_persisted.get("restores", [])
                if isinstance(item, dict)
            }
            if seeded["restoreLegacyId"] not in restore_ids_persisted or rust_drill_id not in restore_ids_persisted:
                raise CutoverVerificationError(f"restore staging entries did not persist: {restores_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-rebalances?policyId={seeded['rebalancePolicyId']}",
                headers=auth_headers,
            )
            reb_persisted = _expect_status(s, 200, raw, context="restart backup rebalance list")
            reb_ids_persisted = {
                item.get("jobId")
                for item in reb_persisted.get("rebalances", [])
                if isinstance(item, dict)
            }
            if (
                seeded["rebalanceLegacyJobId"] not in reb_ids_persisted
                or rust_rebalance_job_id not in reb_ids_persisted
            ):
                raise CutoverVerificationError(f"backup rebalance jobs did not persist: {reb_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/retention/preview",
                method="POST",
                headers=auth_headers,
                payload={"policyId": seeded["retentionPolicyId"]},
            )
            ret_preview_persisted = _expect_status(s, 200, raw, context="restart retention preview")
            if not str(ret_preview_persisted.get("retentionRunId") or ""):
                raise CutoverVerificationError(f"retention preview failed on restart: {ret_preview_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-runs?policyId={seeded['runPolicyId']}",
                headers=auth_headers,
            )
            runs_persisted = _expect_status(s, 200, raw, context="restart backup runs read")
            matching_runs = [
                item
                for item in runs_persisted.get("runs", [])
                if isinstance(item, dict) and item.get("backupId") == rust_run_backup_id
            ]
            if not matching_runs or matching_runs[0].get("phase") != "complete":
                raise CutoverVerificationError(f"backup run did not persist across restart: {runs_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/status",
                headers=auth_headers,
            )
            dr_restart = _expect_status(s, 200, raw, context="restart dr status cache check")
            if (
                int(dr_restart.get("cache", {}).get("entries", 0)) < 1
                or int(dr_restart.get("cache", {}).get("pinnedEntries", 0)) < 1
            ):
                raise CutoverVerificationError(f"component cache health mismatch after restart: {dr_restart!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/waves",
                headers=auth_headers,
            )
            waves_restart = _expect_status(s, 200, raw, context="restart resilience waves read")
            if waves_restart.get("schedule", {}).get("scheduleId") != seeded["waveScheduleId"]:
                raise CutoverVerificationError(f"resilience waves mismatch after restart: {waves_restart!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/capacity-forecast",
                headers=auth_headers,
            )
            cap_restart = _expect_status(s, 200, raw, context="restart resilience capacity forecast read")
            if "managed-local" not in {
                item.get("targetId")
                for item in cap_restart.get("targets", [])
                if isinstance(item, dict)
            }:
                raise CutoverVerificationError(f"resilience capacity forecast mismatch after restart: {cap_restart!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/traces/{rust_trace_id}",
                headers=auth_headers,
            )
            tr_persisted = _expect_status(s, 200, raw, context="restart rust trace detail read")
            if tr_persisted.get("trace", {}).get("traceId") != rust_trace_id:
                raise CutoverVerificationError(f"rust trace did not persist across restart: {tr_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/traces/{seeded['legacyTraceId']}",
                headers=auth_headers,
            )
            tr_legacy_persisted = _expect_status(s, 200, raw, context="restart legacy trace detail read")
            if tr_legacy_persisted.get("trace", {}).get("traceId") != seeded["legacyTraceId"]:
                raise CutoverVerificationError(f"legacy trace missing after restart: {tr_legacy_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/budget",
                headers=auth_headers,
            )
            bud_persisted = _expect_status(s, 200, raw, context="restart budget spend read")
            bud_persisted_today = bud_persisted.get("budget", {}).get("today", {})
            if (
                int(bud_persisted_today.get("promptTokens", 0)) < 115
                or int(bud_persisted_today.get("modelCalls", 0)) < 2
            ):
                raise CutoverVerificationError(f"rust budget spend did not persist across restart: {bud_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/tool-policy",
                headers=auth_headers,
            )
            tp_persisted = _expect_status(s, 200, raw, context="restart tool-policy audit read")
            if seeded["legacyAuditTool"] not in {
                item.get("tool")
                for item in tp_persisted.get("audit", [])
                if isinstance(item, dict)
            }:
                raise CutoverVerificationError(f"tool audit missing after restart: {tp_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/file-reader",
                method="POST",
                headers=auth_headers,
                payload={"fileId": rust_file_id},
            )
            fr_rust_persisted = _expect_status(s, 200, raw, context="restart rust file-reader read")
            fr_rust_text = "\n".join(
                str(chunk.get("text") or "")
                for chunk in fr_rust_persisted.get("chunks", [])
                if isinstance(chunk, dict)
            )
            if "Native Rust uploaded file content" not in fr_rust_text:
                raise CutoverVerificationError(f"rust uploaded file did not persist across restart: {fr_rust_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/media/{seeded['legacyMediaId']}",
                headers=auth_headers,
            )
            media_persisted = _expect_status(s, 200, raw, context="restart media detail read")
            if media_persisted.get("media", {}).get("title") != "Legacy Media Item":
                raise CutoverVerificationError(f"media item missing after restart: {media_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/scheduler",
                headers=auth_headers,
            )
            sched_persisted = _expect_status(s, 200, raw, context="restart scheduler dlq read")
            sched_persisted_dlq = (
                sched_persisted.get("scheduler", {}).get("deadLetterQueue")
                or sched_persisted.get("scheduler", {}).get("dlq")
                or {}
            )
            if int(sched_persisted_dlq.get("count", 0)) < 1:
                raise CutoverVerificationError(f"scheduler dlq missing after restart: {sched_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/gateway/status",
                headers=auth_headers,
            )
            gw_st_persisted = _expect_status(s, 200, raw, context="restart gateway status read")
            rq_counts = gw_st_persisted.get("gateway", {}).get("requestQueue", {}).get("counts", {})
            if int(rq_counts.get("pending", 0)) < 1:
                raise CutoverVerificationError(f"request queue item missing after restart: {gw_st_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-mirrors",
                headers=auth_headers,
            )
            mirrors_persisted = _expect_status(s, 200, raw, context="restart backup mirrors list")
            if not isinstance(mirrors_persisted.get("mirrors"), list):
                raise CutoverVerificationError(f"backup mirrors list mismatch on restart: {mirrors_persisted!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/optimizer",
                headers=auth_headers,
            )
            _expect_status(s, 200, raw, context="restart resilience optimizer read")

        # Phase 6: Offline fenced S0 rollback + post-rollback restart verification.
        rollback_records: dict[str, Any] = {}
        for store_id, info in s0_records.items():
            restored = cutover.rollback_store(info["snapshotDir"], info["destinationDir"], fence=True)
            if int(restored["entries"]) != 0:
                raise CutoverVerificationError(
                    f"{store_id}: expected empty pre-import snapshot after rollback, got {restored!r}"
                )
            rollback_records[store_id] = restored

        with open_gateway("gateway-post-rollback", "python_disabled") as gw:
            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/authority/retention/policy",
                headers=auth_headers,
            )
            rolled_ret = _expect_status(s, 200, raw, context="post-rollback retention read")
            if rolled_ret.get("minimumGenerations") != 100:
                raise CutoverVerificationError(
                    f"expected default minimumGenerations=100 after rollback, got {rolled_ret!r}"
                )

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-catalog",
                headers=auth_headers,
            )
            rolled_cat = _expect_status(s, 200, raw, context="post-rollback catalog read")
            if rolled_cat.get("backups") != [] or rolled_cat.get("chainValid") is not True:
                raise CutoverVerificationError(
                    f"expected empty valid catalog after rollback, got {rolled_cat!r}"
                )

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/audit/{dr_audit_id}/resume",
                method="POST",
                headers=auth_headers,
            )
            _expect_status(s, 404, raw, context="post-rollback dr audit missing check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements",
                headers=auth_headers,
            )
            rolled_retires = _expect_status(s, 200, raw, context="post-rollback backup retirements list")
            if rolled_retires.get("jobs") != []:
                raise CutoverVerificationError(f"expected empty retirements after rollback: {rolled_retires!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-retirements/{rust_retire_job_id}",
                headers=auth_headers,
            )
            _expect_status(s, 404, raw, context="post-rollback backup retirement missing check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-policies/{seeded['continuityPolicyId']}/continuity",
                headers=auth_headers,
            )
            rolled_cont = _expect_status(s, 200, raw, context="post-rollback continuity read")
            if rolled_cont.get("failoverEpoch") != 0 or rolled_cont.get("policyRevision") != 2:
                raise CutoverVerificationError(f"expected default continuity after rollback: {rolled_cont!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-targets/{seeded['drainTargetRust']}/drain",
                headers=auth_headers,
            )
            _expect_status(s, 404, raw, context="post-rollback backup drain missing check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/restores",
                headers=auth_headers,
            )
            rolled_restores = _expect_status(s, 200, raw, context="post-rollback restores list")
            if rolled_restores.get("restores") != []:
                raise CutoverVerificationError(f"expected empty restores after rollback: {rolled_restores!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/drills/{seeded['restoreLegacyId']}",
                headers=auth_headers,
            )
            _expect_status(s, 404, raw, context="post-rollback dr drill missing check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/backup-rebalances?policyId={seeded['rebalancePolicyId']}",
                headers=auth_headers,
            )
            rolled_rebalances = _expect_status(s, 200, raw, context="post-rollback backup rebalances list")
            if rolled_rebalances.get("rebalances") != []:
                raise CutoverVerificationError(f"expected empty rebalances after rollback: {rolled_rebalances!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/retention/preview",
                method="POST",
                headers=auth_headers,
                payload={"policyId": seeded["retentionPolicyId"]},
            )
            _expect_status(s, 404, raw, context="post-rollback retention policy missing check")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/disaster-recovery/status",
                headers=auth_headers,
            )
            rolled_dr = _expect_status(s, 200, raw, context="post-rollback dr status cache check")
            if (
                int(rolled_dr.get("cache", {}).get("entries", 0)) != 0
                or int(rolled_dr.get("cache", {}).get("pinnedEntries", 0)) != 0
            ):
                raise CutoverVerificationError(f"expected cleared component cache after rollback: {rolled_dr!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/waves",
                headers=auth_headers,
            )
            rolled_waves = _expect_status(s, 200, raw, context="post-rollback resilience waves read")
            if rolled_waves.get("schedule") is not None:
                raise CutoverVerificationError(f"expected empty resilience waves after rollback: {rolled_waves!r}")

            s, _, raw = _http_request(
                f"{gw.base_url}/api/workspace/resilience/capacity-forecast",
                headers=auth_headers,
            )
            rolled_cap = _expect_status(s, 200, raw, context="post-rollback resilience capacity forecast read")
            if rolled_cap.get("targets") != []:
                raise CutoverVerificationError(f"expected empty resilience capacity forecast after rollback: {rolled_cap!r}")

        domain_summary = {
            "authority_retention_store": {
                "transfer": {
                    "entries": s0_records["authority_retention_store"]["entries"],
                    "exportDigest": s0_records["authority_retention_store"]["exportDigest"],
                    "entryDigest": s0_records["authority_retention_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"minimumGenerations": 9, "checkpointInterval": 7},
                "rollback": rollback_records["authority_retention_store"],
            },
            "backup_catalog_store": {
                "transfer": {
                    "entries": s0_records["backup_catalog_store"]["entries"],
                    "exportDigest": s0_records["backup_catalog_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_catalog_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"pinnedBackupId": "bk-legacy-2", "unpinnedBackupId": "bk-legacy-1"},
                "rollback": rollback_records["backup_catalog_store"],
            },
            "backup_dr_ledger_store": {
                "transfer": {
                    "entries": s0_records["backup_dr_ledger_store"]["entries"],
                    "exportDigest": s0_records["backup_dr_ledger_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_dr_ledger_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"auditId": dr_audit_id, "targetId": "managed-local"},
                "rollback": rollback_records["backup_dr_ledger_store"],
            },
            "backup_drain_store": {
                "transfer": {
                    "entries": s0_records["backup_drain_store"]["entries"],
                    "exportDigest": s0_records["backup_drain_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_drain_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "drainId": rust_drain_id,
                    "targetId": seeded["drainTargetRust"],
                    "cancelledAfterRestart": True,
                },
                "rollback": rollback_records["backup_drain_store"],
            },
            "backup_replication_store": {
                "transfer": {
                    "entries": s0_records["backup_replication_store"]["entries"],
                    "exportDigest": s0_records["backup_replication_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_replication_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "jobId": rust_rebalance_job_id,
                    "policyId": seeded["rebalancePolicyId"],
                    "backupId": seeded["rebalanceBackupId"],
                },
                "rollback": rollback_records["backup_replication_store"],
            },
            "backup_retention_store": {
                "transfer": {
                    "entries": s0_records["backup_retention_store"]["entries"],
                    "exportDigest": s0_records["backup_retention_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_retention_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "retentionRunId": rust_retention_run_id,
                    "policyId": seeded["retentionPolicyId"],
                },
                "rollback": rollback_records["backup_retention_store"],
            },
            "restore_staging_store": {
                "transfer": {
                    "entries": s0_records["restore_staging_store"]["entries"],
                    "exportDigest": s0_records["restore_staging_store"]["exportDigest"],
                    "entryDigest": s0_records["restore_staging_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "drillId": rust_drill_id,
                    "seededRestoreId": seeded["restoreLegacyId"],
                },
                "rollback": rollback_records["restore_staging_store"],
            },
            "backup_retirement_store": {
                "transfer": {
                    "entries": s0_records["backup_retirement_store"]["entries"],
                    "exportDigest": s0_records["backup_retirement_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_retirement_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"jobId": rust_retire_job_id, "policyId": "pol-rust-1"},
                "rollback": rollback_records["backup_retirement_store"],
            },
            "backup_write_continuity_store": {
                "transfer": {
                    "entries": s0_records["backup_write_continuity_store"]["entries"],
                    "exportDigest": s0_records["backup_write_continuity_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_write_continuity_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "policyId": seeded["continuityPolicyId"],
                    "policyRevision": 3,
                    "failoverEpoch": 2,
                },
                "rollback": rollback_records["backup_write_continuity_store"],
            },
            "backup_component_cache_store": {
                "transfer": {
                    "entries": s0_records["backup_component_cache_store"]["entries"],
                    "exportDigest": s0_records["backup_component_cache_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_component_cache_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"digest": seeded["componentCacheDigest"], "restoreId": rust_remote_restore_id},
                "rollback": rollback_records["backup_component_cache_store"],
            },
            "backup_index_store": {
                "transfer": {
                    "entries": s0_records["backup_index_store"]["entries"],
                    "exportDigest": s0_records["backup_index_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_index_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "seededBackupId": seeded["legacyIndexBackupId"],
                    "committedBackupId": rust_run_backup_id,
                },
                "rollback": rollback_records["backup_index_store"],
            },
            "backup_run_plan_store": {
                "transfer": {
                    "entries": s0_records["backup_run_plan_store"]["entries"],
                    "exportDigest": s0_records["backup_run_plan_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_run_plan_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "policyId": seeded["runPolicyId"],
                    "runId": rust_run_id,
                    "runPlanFiles": len(run_plan_files),
                },
                "rollback": rollback_records["backup_run_plan_store"],
            },
            "backup_spool_store": {
                "transfer": {
                    "entries": s0_records["backup_spool_store"]["entries"],
                    "exportDigest": s0_records["backup_spool_store"]["exportDigest"],
                    "entryDigest": s0_records["backup_spool_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "policyId": seeded["runPolicyId"],
                    "runId": rust_run_id,
                    "backupId": rust_run_backup_id,
                },
                "rollback": rollback_records["backup_spool_store"],
            },
            "resilience_capacity_store": {
                "transfer": {
                    "entries": s0_records["resilience_capacity_store"]["entries"],
                    "exportDigest": s0_records["resilience_capacity_store"]["exportDigest"],
                    "entryDigest": s0_records["resilience_capacity_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {"forecastId": seeded["capacityForecastId"], "targetId": "managed-local"},
                "rollback": rollback_records["resilience_capacity_store"],
            },
            "resilience_scheduler_store": {
                "transfer": {
                    "entries": s0_records["resilience_scheduler_store"]["entries"],
                    "exportDigest": s0_records["resilience_scheduler_store"]["exportDigest"],
                    "entryDigest": s0_records["resilience_scheduler_store"]["entryDigest"],
                    "duplicateImportRefused": True,
                },
                "authoritativeWrite": {
                    "scheduleId": seeded["waveScheduleId"],
                    "coordinationRiskDigest": str(coord_res.get("riskDigest") or ""),
                },
                "rollback": rollback_records["resilience_scheduler_store"],
            },
            "memory_store": {
                "transfer": transferred["coreStores"]["memory_store"],
                "seededId": seeded["memoryId"],
                "createdId": rust_mem_id,
                "deletedOnRestart": True,
            },
            "reminders_store": {
                "transfer": transferred["coreStores"]["reminders_store"],
                "seededId": seeded["reminderId"],
                "createdId": rust_rem_id,
                "deletedOnRestart": True,
            },
            "project_metadata_store": {
                "transfer": transferred["coreStores"]["project_metadata_store"],
                "seededId": seeded["projectId"],
                "createdId": rust_proj_id,
                "renamedSeededProject": "Legacy Project Renamed By Rust",
            },
            "automation_store": {
                "transfer": transferred["coreStores"]["automation_store"],
                "seededId": seeded["automationId"],
                "disabledThenDeleted": True,
            },
            "skills_store": {
                "transfer": transferred["coreStores"]["skills_store"],
                "seededId": seeded["skillId"],
                "createdId": "skill-rust-1",
                "deletedOnRestart": True,
            },
            "semantic_cache_store": {
                "transfer": transferred["coreStores"]["semantic_cache_store"],
                "seededItems": 1,
                "clearedAndPersisted": True,
            },
            "local_rag_store": {
                "transfer": transferred["coreStores"]["local_rag_store"],
                "seededItemId": seeded["ragMemoryItemId"],
                "reindexedMemories": int(rag_reindexed.get("memories", 0)),
                "groundedRustMemoryId": f"memory:{rust_mem_id}",
            },
            "resilience_risk_store": {
                "transfer": transferred["coreStores"]["resilience_risk_store"],
                "assessedRiskDigest": risk_digest,
            },
            "resilience_slo_store": {
                "transfer": transferred["coreStores"]["resilience_slo_store"],
                "sampleKey": "slo-legacy-1",
                "assessedAtRestart": True,
            },
            "resilience_journal_store": {
                "transfer": transferred["coreStores"]["resilience_journal_store"],
                "seededActionId": seeded["actionId"],
                "materializedPlanId": plan_id,
                "planDigest": plan_digest,
            },
            "resilience_wave_store": {
                "transfer": transferred["coreStores"]["resilience_wave_store"],
                "scheduleId": seeded["waveScheduleId"],
                "coordinationRiskDigest": str(coord_res.get("riskDigest") or ""),
            },
            "generated_files_store": {
                "transfer": transferred["coreStores"]["generated_files_store"],
                "seededId": seeded["exportId"],
                "createdId": rust_export_id,
            },
            "observability_trace_store": {
                "transfer": transferred["coreStores"]["observability_trace_store"],
                "seededTraceId": seeded["legacyTraceId"],
                "createdTraceId": rust_trace_id,
            },
            "budget_ledger_store": {
                "transfer": transferred["coreStores"]["budget_ledger_store"],
                "persistedPromptTokens": int(bud_persisted_today.get("promptTokens", 0)),
                "persistedModelCalls": int(bud_persisted_today.get("modelCalls", 0)),
            },
            "tool_audit_store": {
                "transfer": transferred["coreStores"]["tool_audit_store"],
                "seededTool": seeded["legacyAuditTool"],
            },
            "file_cache_store": {
                "transfer": transferred["coreStores"]["file_cache_store"],
                "seededFileId": seeded["legacyFileId"],
                "uploadedFileId": rust_file_id,
            },
            "media_library_store": {
                "transfer": transferred["coreStores"]["media_library_store"],
                "seededMediaId": seeded["legacyMediaId"],
            },
            "scheduler_dlq_store": {
                "transfer": transferred["coreStores"]["scheduler_dlq_store"],
                "seededDlqId": seeded["legacyDlqId"],
            },
            "request_queue_store": {
                "transfer": transferred["coreStores"]["request_queue_store"],
                "seededQueueId": seeded["legacyQueueId"],
                "pendingCount": int(rq_counts.get("pending", 0)),
            },
            "frontend_mirror_store": {
                "transfer": transferred["coreStores"]["frontend_mirror_store"],
                "unmountedUnderPythonAuthoritative": True,
                "mountedUnderPythonDisabled": True,
            },
            "resilience_policy_store": {
                "transfer": transferred["coreStores"]["resilience_policy_store"],
                "mechanicalDenialVerified": True,
            },
            "resilience_cost_store": {
                "transfer": transferred["coreStores"]["resilience_cost_store"],
                "priceCatalogVersion": 1,
            },
            "resilience_optimizer_store": {
                "transfer": transferred["coreStores"]["resilience_optimizer_store"],
                "seededPlanDigest": seeded["legacyOptPlanDigest"],
            },
            "search_cache_store": {
                "transfer": transferred["coreStores"]["search_cache_store"],
                "mechanicalDenialVerified": True,
            },
            "browser_state_store": {
                "transfer": transferred["coreStores"]["browser_state_store"],
                "mechanicalDenialVerified": True,
            },
        }

        return {
            "schema": SCHEMA,
            "ok": True,
            "status": "PASS",
            "completedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "sourceContext": _load_source_context(version),
            "legacySourceRevision": ARCHIVE_COMMIT,
            "mechanicalDenialsVerified": seeded["mechanicalDenialsVerified"],
            "phases": [
                "legacy_python_seed_and_mechanical_denial",
                "fenced_export_verify_snapshot_import_and_duplicate_refusal",
                "gateway_python_authoritative_legacy_reads_and_write_refusals",
                "gateway_python_disabled_authoritative_writes",
                "gateway_restart_persistence_and_deletes",
                "fenced_s0_rollback_and_post_rollback_restart",
            ],
            "domains": domain_summary,
        }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify real-process Rust data-store cutover and rollback end to end"
    )
    parser.add_argument("--binaries-dir", required=True, type=Path)
    parser.add_argument("--static-dir", type=Path, default=PROJECT_ROOT / "static")
    parser.add_argument(
        "--out",
        type=Path,
        default=PROJECT_ROOT / "artifacts" / "native-default-image" / "rust-store-cutover.json",
    )
    parser.add_argument("--windows", action="store_true", default=os.name == "nt")
    parser.add_argument("--posix", action="store_true")
    parsed = parser.parse_args(argv)

    windows_mode = False if parsed.posix else bool(parsed.windows)
    try:
        report = verify_rust_store_cutover(
            binaries_dir=parsed.binaries_dir,
            static_dir=parsed.static_dir,
            windows=windows_mode,
        )
    except (CutoverVerificationError, cutover.CutoverError, OSError, ValueError, subprocess.SubprocessError) as exc:
        print(f"rust-store cutover verification failed: {exc}", file=sys.stderr)
        return 1

    parsed.out.parent.mkdir(parents=True, exist_ok=True)
    parsed.out.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    print(json.dumps({"status": report["status"], "domains": list(report["domains"]), "out": str(parsed.out)}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

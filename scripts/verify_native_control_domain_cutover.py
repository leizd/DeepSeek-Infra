#!/usr/bin/env python3
"""Verify real-process Go control-domain cutover, public writes, restart, and rollback.

Exercises isolated legacy Python data -> mechanical SQLite fencing & export ->
offline attested Go import -> signed control-domain-promotion-v1 cutover ->
authenticated public API reads & writes through Rust deepseek-gateway -> Go
deepseekd -> unauthorized/stale-epoch/duplicate refusals -> restart persistence ->
unauthenticated rollback to shadow -> post-rollback restart persistence.
"""

from __future__ import annotations

import argparse
import base64
from contextlib import closing
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from typing import Any
from urllib.parse import urlparse

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from deepseek_infra.infra.diagnostics.evidence_revision import capture_source_context  # noqa: E402
from deepseek_infra.infra.native_runtime.authority import PythonWriterMechanicallyDeniedError  # noqa: E402
from deepseek_infra.infra.workspace import (  # noqa: E402
    backup_control,
    backup_control_authority,
    backup_scheduler,
)
from scripts.native_control_handoff import export_and_fence  # noqa: E402

REPORT_SCHEMA = "native-control-domain-cutover-v1"
SUPPORTED_DOMAINS = ("policy", "target")
ADDITIONAL_CONTROL_DOMAINS = (
    "scheduler_run",
    "action",
    "risk",
    "wave",
    "peer",
    "grant",
    "session",
    "transfer",
    "forecast",
    "agent_run",
)
FENCED_ADDITIONAL_DOMAINS = frozenset({"scheduler_run", "action", "wave", "transfer"})
NON_FENCED_ADDITIONAL_DOMAINS = ("risk", "peer", "grant", "session", "forecast", "agent_run")
DOMAIN_INITIAL_STATE: dict[str, str] = {
    "scheduler_run": "queued",
    "action": "PENDING",
    "risk": "OPEN",
    "wave": "PLANNED",
    "peer": "PENDING",
    "grant": "ACTIVE",
    "session": "PENDING",
    "transfer": "PROPOSED",
    "forecast": "ACTIVE",
    "agent_run": "created",
}
MUTATION_V2_SIGNATURE_DOMAIN = b"deepseek-infra:control-mutation-request-v2\x00"
TEST_AGE_RECIPIENT = "age1fu59d59ghmr8x2t5dyzjs9xdcjgnakujp7mjy7cz2v7fq6vjqypskh4e62"
FLEET_ID = "cutover-verify-fleet"
ENVIRONMENT = "isolated"


class CutoverVerificationError(RuntimeError):
    """Raised when a cutover, refusal, persistence, or rollback check fails."""


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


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
            generator="scripts/verify_native_control_domain_cutover.py",
            schema_version=2,
        )
    return {
        "testedRevision": os.environ.get("GITHUB_SHA", ""),
        "sourceTreeDirty": False,
        "version": version,
    }


def _executable_name(stem: str, *, windows: bool) -> str:
    return f"{stem}.exe" if windows else stem


def _http_request(
    url: str,
    *,
    method: str = "GET",
    host: str | None = None,
    token: str | None = None,
    payload: Any | None = None,
    raw_body: bytes | None = None,
    timeout: float = 10.0,
) -> tuple[int, dict[str, str], str]:
    if payload is not None and raw_body is not None:
        raise ValueError("payload and raw_body are mutually exclusive")
    parsed = urlparse(url)
    if parsed.scheme != "http" or not parsed.hostname:
        raise ValueError(f"Unsupported HTTP URL: {url!r}")
    port = parsed.port or 80
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"

    body_bytes: bytes | None = raw_body
    headers: dict[str, str] = {}
    if host is not None:
        headers["Host"] = host
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    if payload is not None:
        body_bytes = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        headers["Content-Type"] = "application/json"
    elif raw_body is not None:
        headers["Content-Type"] = "application/json"

    conn = http.client.HTTPConnection(parsed.hostname, port, timeout=timeout)
    try:
        conn.request(method, path, body=body_bytes, headers=headers)
        resp = conn.getresponse()
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        body = resp.read().decode("utf-8", errors="replace")
        return resp.status, resp_headers, body
    finally:
        conn.close()


def _parse_json(body: str, *, context: str) -> dict[str, Any]:
    try:
        parsed = json.loads(body)
    except json.JSONDecodeError as exc:
        raise CutoverVerificationError(f"{context}: invalid JSON response: {body[:400]!r}") from exc
    if not isinstance(parsed, dict):
        raise CutoverVerificationError(f"{context}: expected JSON object, got {type(parsed).__name__}")
    return parsed


def _assert_status(actual: int, expected: int | tuple[int, ...], body: str, *, context: str) -> None:
    allowed = (expected,) if isinstance(expected, int) else expected
    if actual not in allowed:
        raise CutoverVerificationError(f"{context}: expected status {allowed}, got {actual}, body={body[:600]!r}")


def _write_projection(directory: Path, record: dict[str, Any], record_id: str) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / f"{record_id}.json").write_text(
        json.dumps(record, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
        newline="\n",
    )


def _seed_isolated_python_source(base_dir: Path, domain: str, transfer_id: str) -> dict[str, Any]:
    """Create isolated Python-owned control data, export, and mechanically fence it."""
    if domain not in SUPPORTED_DOMAINS:
        raise ValueError(f"Unsupported domain: {domain!r}")

    resolved_base = base_dir.resolve()
    control_dir = resolved_base / ".backup-control"
    control_db = control_dir / "control.sqlite3"
    scheduler_dir = resolved_base / ".backup-scheduler"
    scheduler_db = scheduler_dir / "scheduler.db"
    projection_dir = resolved_base / (".backup-policies" if domain == "policy" else ".backup-targets")
    checkpoint_path = resolved_base / "checkpoint.json"
    manifest_path = resolved_base / f"{domain}-export.json"

    orig_control_dir = backup_control.CONTROL_DIR
    orig_control_db = backup_control.CONTROL_DB
    orig_scheduler_dir = backup_scheduler.BACKUP_SCHEDULER_DIR
    orig_mode = os.environ.get("DEEPSEEK_RUNTIME_MODE")
    orig_go_ctrl = os.environ.pop("DEEPSEEK_GO_CONTROL", None)

    try:
        backup_control.CONTROL_DIR = control_dir
        backup_control.CONTROL_DB = control_db
        backup_scheduler.BACKUP_SCHEDULER_DIR = scheduler_dir
        os.environ["DEEPSEEK_RUNTIME_MODE"] = "python_authoritative"
        backup_control_authority.configure_authority_anchor_roots(None)
        backup_control_authority.configure_authority_anchor_stores(None)

        if domain == "policy":
            backup_control.create_policy(
                {
                    "policyId": "p-legacy-1",
                    "name": "legacy-python-policy",
                    "enabled": True,
                    "targetId": "managed-local",
                    "primaryTargetId": "managed-local",
                    "schedule": {"cron": "0 3 * * *", "timezone": "UTC", "misfirePolicy": "skip"},
                    "protection": {"mode": "age-recipient", "recipients": [TEST_AGE_RECIPIENT]},
                    "createdAt": "2026-09-29T00:00:00Z",
                    "updatedAt": "2026-09-29T00:00:00Z",
                }
            )
            backup_control.mutate_policy(
                "p-legacy-1",
                expected_revision=1,
                mutate=lambda old: {**old, "enabled": False},
            )
            listed = backup_control.list_policies()
            for item in listed:
                _write_projection(projection_dir, item, str(item["policyId"]))
        else:
            backup_control.upsert_target(
                {
                    "targetId": "t-legacy-1",
                    "kind": "s3",
                    "topologyGeneration": 1,
                    "credentialReference": "env:CUTOVER_VERIFY_TARGET",
                    "drainState": "active",
                }
            )
            listed = backup_control.list_targets()
            for item in listed:
                _write_projection(projection_dir, item, str(item["targetId"]))
            backup_scheduler.record_target_health("t-legacy-1", "healthy")
            backup_scheduler.record_target_health("t-legacy-blocked", "blocked", "provider timeout")

        checkpoint = backup_control_authority.snapshot_authority_from_control_db()
        backup_control_authority.record_local_authority_head(checkpoint)
        checkpoint_path.write_text(
            json.dumps(checkpoint, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n",
            encoding="utf-8",
            newline="\n",
        )
        manifest = export_and_fence(
            control_db,
            checkpoint_path,
            manifest_path,
            domain,
            transfer_id,
            projection_dir=projection_dir,
            scheduler_db=scheduler_db if domain == "target" else None,
        )

        # Verify mechanical Python denial immediately after fencing.
        if domain == "policy":
            try:
                backup_control.create_policy({"policyId": "p-after-fence", "policyRevision": 1})
            except PythonWriterMechanicallyDeniedError:
                pass
            else:
                raise CutoverVerificationError("Python create_policy succeeded after control fence was installed")
        else:
            try:
                backup_control.upsert_target({"targetId": "t-after-fence", "kind": "s3", "topologyGeneration": 1})
            except (PythonWriterMechanicallyDeniedError, sqlite3.DatabaseError):
                pass
            else:
                raise CutoverVerificationError("Python upsert_target succeeded after control fence was installed")
            try:
                backup_scheduler.record_target_health("t-legacy-1", "blocked", "post-fence")
            except sqlite3.DatabaseError:
                pass
            else:
                raise CutoverVerificationError("Python record_target_health succeeded after scheduler fence was installed")

        # Checkpoint WAL into standalone clean reads before Go reads the DBs.
        for db_path in [control_db, *([scheduler_db] if domain == "target" else [])]:
            with closing(sqlite3.connect(db_path)) as conn:
                conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")

        return {
            "domain": domain,
            "controlDb": control_db,
            "schedulerDb": scheduler_db if domain == "target" else None,
            "projectionDir": projection_dir,
            "checkpointPath": checkpoint_path,
            "checkpoint": checkpoint,
            "manifestPath": manifest_path,
            "manifest": manifest,
        }
    finally:
        backup_control.CONTROL_DIR = orig_control_dir
        backup_control.CONTROL_DB = orig_control_db
        backup_scheduler.BACKUP_SCHEDULER_DIR = orig_scheduler_dir
        if orig_mode is None:
            os.environ.pop("DEEPSEEK_RUNTIME_MODE", None)
        else:
            os.environ["DEEPSEEK_RUNTIME_MODE"] = orig_mode
        if orig_go_ctrl is not None:
            os.environ["DEEPSEEK_GO_CONTROL"] = orig_go_ctrl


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


class _NativeStack:
    """Manages one real deepseekd + one real deepseek-gateway process pair."""

    def __init__(
        self,
        *,
        binaries_dir: Path,
        static_dir: Path,
        go_store_dir: Path,
        runtime_root: Path,
        sys_temp_dir: Path,
        internal_bearer: str,
        public_token: str,
        promotion_public_key: str,
        owner: str,
        windows: bool,
        log_dir: Path,
        mutation_signer_public_key: str = "",
    ) -> None:
        self.binaries_dir = binaries_dir
        self.static_dir = static_dir
        self.go_store_dir = go_store_dir
        self.runtime_root = runtime_root
        self.sys_temp_dir = sys_temp_dir
        self.internal_bearer = internal_bearer
        self.public_token = public_token
        self.promotion_public_key = promotion_public_key
        self.mutation_signer_public_key = mutation_signer_public_key
        self.owner = owner
        self.windows = windows
        self.log_dir = log_dir
        self.go_port = _free_port()
        self.gateway_port = _free_port()
        self.go_url = f"http://127.0.0.1:{self.go_port}"
        self.gateway_url = f"http://127.0.0.1:{self.gateway_port}"
        self._go_proc: subprocess.Popen[str] | None = None
        self._gw_proc: subprocess.Popen[str] | None = None
        self._go_log: Any = None
        self._gw_log: Any = None
        self.writer_fence = 0

    def __enter__(self) -> _NativeStack:
        self.start()
        return self

    def __exit__(self, *_args: Any) -> None:
        self.stop()

    def start(self) -> None:
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.go_store_dir.mkdir(parents=True, exist_ok=True)
        self.runtime_root.mkdir(parents=True, exist_ok=True)
        self.sys_temp_dir.mkdir(parents=True, exist_ok=True)
        creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if self.windows and os.name == "nt" else 0

        deepseekd_bin = self.binaries_dir / _executable_name("deepseekd", windows=self.windows)
        gateway_bin = self.binaries_dir / _executable_name("deepseek-gateway", windows=self.windows)

        base_env = dict(os.environ)
        for key in ("DEEPSEEKD_SHADOW_STORE", "DEEPSEEKD_NATIVE_PROFILE_ID", "DEEPSEEKD_EXPECTED_WRITER_FENCE"):
            base_env.pop(key, None)

        go_env = {
            **base_env,
            "DEEPSEEKD_MODE": "authoritative",
            "DEEPSEEKD_LISTEN": f"127.0.0.1:{self.go_port}",
            "DEEPSEEKD_PRODUCTION_STORE": str(self.go_store_dir),
            "DEEPSEEKD_SHADOW_STORE": "",
            "DEEPSEEKD_OWNER": self.owner,
            "DEEPSEEKD_CONTROL_AUTHORITY": "true",
            "DEEPSEEKD_INTERNAL_BEARER": self.internal_bearer,
            "DEEPSEEKD_PROMOTION_SIGNER_KEY": self.promotion_public_key,
            "DEEPSEEKD_FLEET_ID": FLEET_ID,
            "DEEPSEEKD_ENVIRONMENT": ENVIRONMENT,
            "DEEPSEEK_INFRA_ROOT": str(self.runtime_root),
            "AUTH_DISABLED": "false",
            "AUTH_TOKEN": self.public_token,
            "AUTH_ALLOWED_HOSTS": "",
            "HOST": "127.0.0.1",
            "TMPDIR": str(self.sys_temp_dir),
            "TMP": str(self.sys_temp_dir),
            "TEMP": str(self.sys_temp_dir),
        }
        if self.mutation_signer_public_key:
            go_env["DEEPSEEKD_MUTATION_SIGNER_KEY"] = self.mutation_signer_public_key
        self._go_log = (self.log_dir / "deepseekd.log").open("w+", encoding="utf-8", errors="replace")
        self._go_proc = subprocess.Popen(
            [str(deepseekd_bin)],
            cwd=str(self.runtime_root),
            env=go_env,
            stdout=self._go_log,
            stderr=subprocess.STDOUT,
            text=True,
            creationflags=creationflags,
        )

        deadline = time.monotonic() + 45.0
        while time.monotonic() < deadline:
            if self._go_proc.poll() is not None:
                self._go_log.flush()
                self._go_log.seek(0)
                raise CutoverVerificationError(f"deepseekd exited early ({self._go_proc.returncode}):\n{self._go_log.read()[-2000:]}")
            try:
                status, headers, _ = _http_request(f"{self.go_url}/healthz", timeout=2.0)
                if status == 200:
                    raw_fence = headers.get("x-deepseek-writer-fence", "").strip()
                    self.writer_fence = int(raw_fence) if raw_fence else 0
                    if self.writer_fence <= 0:
                        raise CutoverVerificationError(f"deepseekd missing positive X-DeepSeek-Writer-Fence: {headers!r}")
                    break
            except (OSError, ValueError):
                pass
            time.sleep(0.15)
        else:
            self.stop()
            raise CutoverVerificationError(f"deepseekd did not become ready on {self.go_url}")

        gw_env = {
            **base_env,
            "GATEWAY_BIND_ADDR": f"127.0.0.1:{self.gateway_port}",
            "GO_CONTROL_ADDR": self.go_url,
            "DEEPSEEK_INTERNAL_BEARER": self.internal_bearer,
            "DEEPSEEK_RUNTIME_MODE": "python_disabled",
            "AUTH_DISABLED": "false",
            "AUTH_TOKEN": self.public_token,
            "AUTH_ALLOWED_HOSTS": "",
            "HOST": "127.0.0.1",
            "DEEPSEEK_INFRA_STATIC_DIR": str(self.static_dir),
            "DEEPSEEK_INFRA_ROOT": str(self.runtime_root),
            "DEEPSEEK_BACKUP_MIRROR_DIR": str(self.runtime_root / ".backup-mirror"),
            "TMPDIR": str(self.sys_temp_dir),
            "TMP": str(self.sys_temp_dir),
            "TEMP": str(self.sys_temp_dir),
        }
        self._gw_log = (self.log_dir / "deepseek-gateway.log").open("w+", encoding="utf-8", errors="replace")
        self._gw_proc = subprocess.Popen(
            [str(gateway_bin)],
            cwd=str(self.runtime_root),
            env=gw_env,
            stdout=self._gw_log,
            stderr=subprocess.STDOUT,
            text=True,
            creationflags=creationflags,
        )

        deadline = time.monotonic() + 45.0
        while time.monotonic() < deadline:
            if self._gw_proc.poll() is not None:
                self._gw_log.flush()
                self._gw_log.seek(0)
                raise CutoverVerificationError(
                    f"deepseek-gateway exited early ({self._gw_proc.returncode}):\n{self._gw_log.read()[-2000:]}"
                )
            try:
                status, _, _ = _http_request(f"{self.gateway_url}/healthz", host="127.0.0.1", timeout=2.0)
                if status == 200:
                    break
            except OSError:
                pass
            time.sleep(0.15)
        else:
            self.stop()
            raise CutoverVerificationError(f"deepseek-gateway did not become ready on {self.gateway_url}")

    def stop(self) -> None:
        if self._gw_proc is not None:
            _stop_process(self._gw_proc, windows=self.windows)
            self._gw_proc = None
        if self._go_proc is not None:
            _stop_process(self._go_proc, windows=self.windows)
            self._go_proc = None
        for handle in (self._gw_log, self._go_log):
            if handle is not None:
                handle.close()
        self._gw_log = None
        self._go_log = None


def _run_cli(binary: Path, args: list[str], *, env: dict[str, str] | None = None, context: str) -> dict[str, Any]:
    proc_env = dict(os.environ if env is None else env)
    completed = subprocess.run(
        [str(binary), *args],
        capture_output=True,
        text=True,
        timeout=60,
        env=proc_env,
    )
    if completed.returncode != 0:
        raise CutoverVerificationError(f"{context} failed ({completed.returncode}): {completed.stderr.strip() or completed.stdout.strip()}")
    return _parse_json(completed.stdout.strip(), context=context)


def _derive_promotion_keypair(promo_bin: Path, key_file: Path) -> tuple[str, str]:
    seed = secrets.token_bytes(32)
    import base64

    encoded_seed = base64.urlsafe_b64encode(seed).decode("ascii").rstrip("=")
    key_file.write_text(encoded_seed + "\n", encoding="utf-8", newline="\n")
    if os.name != "nt":
        os.chmod(key_file, 0o600)
    out = _run_cli(
        promo_bin,
        ["-print-public-key"],
        env={**os.environ, "DEEPSEEK_PROMOTION_PRIVATE_KEY_FILE": str(key_file)},
        context="control-domain-promotion -print-public-key",
    )
    public_key = str(out.get("publicKey") or "")
    signer_key_id = str(out.get("signerKeyId") or "")
    if not public_key or not signer_key_id:
        raise CutoverVerificationError(f"Invalid -print-public-key output: {out!r}")
    return public_key, signer_key_id


_ED25519_Q = (1 << 255) - 19
_ED25519_L = (1 << 252) + 27742317777372353535851937790883648493
_ED25519_D = (-121665 * pow(121666, _ED25519_Q - 2, _ED25519_Q)) % _ED25519_Q
_ED25519_I = pow(2, (_ED25519_Q - 1) // 4, _ED25519_Q)
_ED25519_BY = (4 * pow(5, _ED25519_Q - 2, _ED25519_Q)) % _ED25519_Q
_ED25519_BX_SQ = ((_ED25519_BY * _ED25519_BY - 1) * pow(_ED25519_D * _ED25519_BY * _ED25519_BY + 1, _ED25519_Q - 2, _ED25519_Q)) % _ED25519_Q
_ED25519_BX = pow(_ED25519_BX_SQ, (_ED25519_Q + 3) // 8, _ED25519_Q)
if (_ED25519_BX * _ED25519_BX - _ED25519_BX_SQ) % _ED25519_Q != 0:
    _ED25519_BX = (_ED25519_BX * _ED25519_I) % _ED25519_Q
if _ED25519_BX & 1:
    _ED25519_BX = _ED25519_Q - _ED25519_BX
_ED25519_B = (_ED25519_BX, _ED25519_BY, 1, (_ED25519_BX * _ED25519_BY) % _ED25519_Q)


def _ed_add(p: tuple[int, int, int, int], q: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p
    x2, y2, z2, t2 = q
    a = ((y1 - x1) * (y2 - x2)) % _ED25519_Q
    b = ((y1 + x1) * (y2 + x2)) % _ED25519_Q
    c = (2 * t1 * t2 * _ED25519_D) % _ED25519_Q
    d = (2 * z1 * z2) % _ED25519_Q
    e = (b - a) % _ED25519_Q
    f = (d - c) % _ED25519_Q
    g = (d + c) % _ED25519_Q
    h = (b + a) % _ED25519_Q
    return ((e * f) % _ED25519_Q, (g * h) % _ED25519_Q, (f * g) % _ED25519_Q, (e * h) % _ED25519_Q)


def _ed_scalarmult(p: tuple[int, int, int, int], scalar: int) -> tuple[int, int, int, int]:
    acc = (0, 1, 1, 0)
    addend = p
    k = scalar
    while k > 0:
        if k & 1:
            acc = _ed_add(acc, addend)
        addend = _ed_add(addend, addend)
        k >>= 1
    return acc


def _ed_encode_point(p: tuple[int, int, int, int]) -> bytes:
    x, y, z, _ = p
    z_inv = pow(z, _ED25519_Q - 2, _ED25519_Q)
    rx = (x * z_inv) % _ED25519_Q
    ry = (y * z_inv) % _ED25519_Q
    encoded = bytearray(ry.to_bytes(32, "little"))
    if rx & 1:
        encoded[31] |= 0x80
    return bytes(encoded)


def _ed_clamp_digest(seed: bytes) -> tuple[int, bytes]:
    digest = hashlib.sha512(seed).digest()
    a_bytes = bytearray(digest[:32])
    a_bytes[0] &= 248
    a_bytes[31] &= 127
    a_bytes[31] |= 64
    return int.from_bytes(a_bytes, "little"), digest[32:]


def _ed25519_public_from_seed_pure(seed: bytes) -> bytes:
    a, _ = _ed_clamp_digest(seed)
    return _ed_encode_point(_ed_scalarmult(_ED25519_B, a))


def _ed25519_sign_pure(seed: bytes, message: bytes) -> bytes:
    a, prefix = _ed_clamp_digest(seed)
    pub = _ed_encode_point(_ed_scalarmult(_ED25519_B, a))
    r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % _ED25519_L
    r_bytes = _ed_encode_point(_ed_scalarmult(_ED25519_B, r))
    k = int.from_bytes(hashlib.sha512(r_bytes + pub + message).digest(), "little") % _ED25519_L
    s = (r + k * a) % _ED25519_L
    return r_bytes + s.to_bytes(32, "little")


def _ed25519_public_from_seed(seed: bytes) -> bytes:
    try:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
        from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
    except ImportError:
        return _ed25519_public_from_seed_pure(seed)
    return Ed25519PrivateKey.from_private_bytes(seed).public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)


def _ed25519_sign(seed: bytes, message: bytes) -> bytes:
    try:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    except ImportError:
        return _ed25519_sign_pure(seed, message)
    return Ed25519PrivateKey.from_private_bytes(seed).sign(message)


def _b64url_nopad(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).decode("ascii").rstrip("=")


def _derive_ed25519_signer(seed: bytes | None = None) -> tuple[bytes, str, str]:
    key_seed = secrets.token_bytes(32) if seed is None else seed
    if len(key_seed) != 32:
        raise ValueError("Ed25519 seed must be 32 bytes")
    pub_raw = _ed25519_public_from_seed(key_seed)
    pub_b64 = _b64url_nopad(pub_raw)
    signer_key_id = "ctrl-signer-" + hashlib.sha256(pub_raw).hexdigest()[:16]
    return key_seed, pub_b64, signer_key_id


def _canonical_signing_json(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("utf-8")


def _typed_digest(value: Any) -> str:
    return "sha256:" + hashlib.sha256(_canonical_signing_json(value)).hexdigest()


def _sign_control_mutation_v2(
    *,
    seed: bytes,
    public_key: str,
    domain: str,
    action_id: str,
    execution_epoch: int,
    revision: int,
    fencing_token: int,
    operation_id: str,
    request_id: str,
    nonce: str,
    record_id: str,
    record_revision: int,
    state: str,
    record_payload: dict[str, Any],
    issued_at: str | None = None,
    expires_at: str | None = None,
) -> tuple[dict[str, Any], bytes]:
    pub_raw = base64.urlsafe_b64decode(public_key + "=" * (-len(public_key) % 4))
    signer_key_id = "ctrl-signer-" + hashlib.sha256(pub_raw).hexdigest()[:16]
    now_epoch = int(time.time())
    issued = issued_at or time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now_epoch - 5))
    expires = expires_at or time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now_epoch + 240))
    payload_obj: dict[str, Any] = {
        "intent": "apply-mutation",
        "recordId": record_id,
        "recordPayload": record_payload,
        "revision": record_revision,
        "state": state,
    }
    unsigned: dict[str, Any] = {
        "actionId": action_id,
        "domain": domain,
        "environment": ENVIRONMENT,
        "executionEpoch": execution_epoch,
        "expiresAt": expires,
        "fencingToken": fencing_token,
        "fleetId": FLEET_ID,
        "issuedAt": issued,
        "mode": "shadow",
        "nonce": nonce,
        "operation": "apply-mutation",
        "operationId": operation_id,
        "payload": payload_obj,
        "payloadDigest": _typed_digest(payload_obj),
        "requestId": request_id,
        "revision": revision,
        "role": "control-plane",
        "runtime": "go",
        "schema": "control-mutation-request-v2",
        "schemaVersion": 2,
        "signatureAlgorithm": "Ed25519",
        "signerKeyId": signer_key_id,
    }
    unsigned["digest"] = _typed_digest(unsigned)
    canonical_unsigned = _canonical_signing_json(unsigned)
    signature = _b64url_nopad(_ed25519_sign(seed, MUTATION_V2_SIGNATURE_DOMAIN + canonical_unsigned))
    signed = {**unsigned, "signature": signature}
    return signed, _canonical_signing_json(signed)


def _build_signed_transition_body(
    *,
    domain: str,
    to_state: str,
    expected_revision: int,
    expected_epoch: int,
    fencing_token: int,
    transfer_id: str,
    checkpoint: dict[str, Any],
    promotion_bytes: bytes,
) -> bytes:
    prefix = json.dumps(
        {
            "Domain": domain,
            "To": to_state,
            "ExpectedRevision": expected_revision,
            "ExpectedEpoch": expected_epoch,
            "FencingToken": fencing_token,
            "TransferID": transfer_id,
            "Authority": checkpoint,
        },
        ensure_ascii=False,
        separators=(",", ":"),
    )
    return (prefix[:-1] + ',"promotion":' + promotion_bytes.decode("utf-8") + "}").encode("utf-8")


def _assert_public_auth_refusals(gateway_url: str, public_token: str, path: str, *, write_method: str) -> None:
    for label, method, host, token, expected in (
        ("read missing bearer", "GET", "127.0.0.1", None, 401),
        ("read wrong bearer", "GET", "127.0.0.1", "wrong-" + public_token, 401),
        ("read foreign host", "GET", "evil.example", public_token, 403),
        ("write missing bearer", write_method, "127.0.0.1", None, 401),
        ("write wrong bearer", write_method, "127.0.0.1", "wrong-" + public_token, 401),
        ("write foreign host", write_method, "evil.example", public_token, 403),
    ):
        payload: dict[str, Any] | None = {} if method in ("POST", "PATCH") else None
        status, _, body = _http_request(f"{gateway_url}{path}", method=method, host=host, token=token, payload=payload)
        _assert_status(status, expected, body, context=f"public auth refusal ({label} {method} {path})")


def verify_domain(
    domain: str,
    *,
    binaries_dir: Path,
    static_dir: Path,
    scratch_root: Path,
    windows: bool,
) -> dict[str, Any]:
    if domain not in SUPPORTED_DOMAINS:
        raise ValueError(f"Unsupported domain: {domain!r}")

    domain_root = (scratch_root / domain).resolve()
    python_dir = domain_root / "python-source"
    go_store_dir = domain_root / "go-control"
    runtime_root = domain_root / "runtime-root"
    sys_temp_dir = domain_root / "sys-temp"
    external_targets_dir = domain_root / "external-targets"
    artifacts_dir = domain_root / "artifacts"
    logs_dir = domain_root / "logs"
    for directory in (python_dir, go_store_dir, runtime_root, sys_temp_dir, external_targets_dir, artifacts_dir, logs_dir):
        directory.mkdir(parents=True, exist_ok=True)

    import_bin = binaries_dir / _executable_name("control-inventory-import", windows=windows)
    promo_bin = binaries_dir / _executable_name("control-domain-promotion", windows=windows)

    transfer_id = f"cutover-{domain}-1"
    seeded = _seed_isolated_python_source(python_dir, domain, transfer_id)

    key_file = artifacts_dir / "promotion.seed"
    promotion_public_key, signer_key_id = _derive_promotion_keypair(promo_bin, key_file)
    internal_bearer = secrets.token_hex(24)
    public_token = secrets.token_hex(16)

    def make_stack(cycle: int) -> _NativeStack:
        return _NativeStack(
            binaries_dir=binaries_dir,
            static_dir=static_dir,
            go_store_dir=go_store_dir,
            runtime_root=runtime_root,
            sys_temp_dir=sys_temp_dir,
            internal_bearer=internal_bearer,
            public_token=public_token,
            promotion_public_key=promotion_public_key,
            owner=f"cutover-{domain}-boot-{cycle}",
            windows=windows,
            log_dir=logs_dir / f"boot-{cycle}",
        )

    public_collection = "/api/workspace/backup-policies" if domain == "policy" else "/api/workspace/backup-targets"
    writer_fences: list[int] = []
    checks: dict[str, Any] = {"domain": domain, "transferId": transfer_id, "signerKeyId": signer_key_id}

    # Boot #1: pre-promotion checks, authority claim, dual_evaluate transition.
    with make_stack(1) as stack:
        writer_fences.append(stack.writer_fence)

        # Internal bearer refusals on Go control plane.
        s, _, b = _http_request(f"{stack.go_url}/internal/cutover/status?domain={domain}")
        _assert_status(s, 401, b, context="internal route without bearer")
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/status?domain={domain}",
            token="wrong-" + internal_bearer,
        )
        _assert_status(s, 401, b, context="internal route with wrong bearer")

        # Public edge before promotion must fail closed with 503 GO_CONTROL_NOT_AUTHORITATIVE.
        s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
        _assert_status(s, 503, b, context="public list before promotion")
        if "GO_CONTROL_NOT_AUTHORITATIVE" not in b:
            raise CutoverVerificationError(f"expected GO_CONTROL_NOT_AUTHORITATIVE before promotion, got {b!r}")
        s, _, b = _http_request(
            f"{stack.gateway_url}{public_collection}",
            method="POST",
            host="127.0.0.1",
            token=public_token,
            payload={"name": "pre-promotion-refused"},
        )
        _assert_status(s, 503, b, context="public write before promotion")

        # Authority claim + idempotent replay.
        s, _, b = _http_request(
            f"{stack.go_url}/internal/authority/claim",
            method="POST",
            token=internal_bearer,
            payload=seeded["checkpoint"],
        )
        _assert_status(s, 200, b, context="first authority claim")
        if not _parse_json(b, context="authority claim").get("advanced"):
            raise CutoverVerificationError(f"expected first authority claim advanced=true: {b!r}")
        s, _, b = _http_request(
            f"{stack.go_url}/internal/authority/claim",
            method="POST",
            token=internal_bearer,
            payload=seeded["checkpoint"],
        )
        _assert_status(s, 200, b, context="duplicate authority claim")
        if _parse_json(b, context="duplicate authority claim").get("advanced") is not False:
            raise CutoverVerificationError(f"expected duplicate authority claim advanced=false: {b!r}")

        # shadow -> dual_evaluate.
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/status?domain={domain}",
            token=internal_bearer,
        )
        _assert_status(s, 200, b, context="initial cutover status")
        idle = _parse_json(b, context="initial cutover status")
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "dual_evaluate",
                "ExpectedRevision": idle["revision"],
                "ExpectedEpoch": idle["epoch"],
                "FencingToken": idle["fencingToken"],
                "TransferID": f"{transfer_id}-dual",
            },
        )
        _assert_status(s, 200, b, context="shadow -> dual_evaluate")
        dual_rec = _parse_json(b, context="dual_evaluate record")
        if dual_rec.get("state") != "dual_evaluate":
            raise CutoverVerificationError(f"expected dual_evaluate, got {dual_rec!r}")

    # Offline attested import while deepseekd is stopped.
    import_args = [
        "-store-dir",
        str(go_store_dir),
        "-source-db",
        str(seeded["controlDb"]),
        "-manifest",
        str(seeded["manifestPath"]),
        "-owner",
        f"cutover-importer-{domain}",
        "-projection-dir",
        str(seeded["projectionDir"]),
    ]
    if seeded["schedulerDb"] is not None:
        import_args.extend(["-scheduler-db", str(seeded["schedulerDb"])])
    import_result = _run_cli(import_bin, import_args, context="control-inventory-import")
    if import_result.get("imported") != 1 or import_result.get("transferId") != transfer_id:
        raise CutoverVerificationError(f"unexpected import result: {import_result!r}")
    checks["imported"] = import_result

    # Boot #2: signed promotion, stale-epoch/replay refusals, and public CRUD.
    with make_stack(2) as stack:
        writer_fences.append(stack.writer_fence)
        if writer_fences[-1] <= writer_fences[-2]:
            raise CutoverVerificationError(f"writer fence did not advance across restart: {writer_fences}")

        s, _, b = _http_request(f"{stack.go_url}/internal/cutover/status?domain={domain}", token=internal_bearer)
        _assert_status(s, 200, b, context="dual_evaluate status")
        dual_cutover = _parse_json(b, context="dual_evaluate status")

        # Refusals before promotion: unsigned, stale epoch, stale revision, stale fence, action dispatch fence.
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": transfer_id,
                "Authority": seeded["checkpoint"],
            },
        )
        _assert_status(s, 409, b, context="unsigned promotion refusal")
        if "PROMOTION_ARTIFACT_INVALID" not in b:
            raise CutoverVerificationError(f"expected PROMOTION_ARTIFACT_INVALID, got {b!r}")

        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"] - 1,
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-stale-epoch",
            },
        )
        _assert_status(s, 409, b, context="stale epoch transition refusal")
        if "STALE_EXECUTION_EPOCH" not in b:
            raise CutoverVerificationError(f"expected STALE_EXECUTION_EPOCH, got {b!r}")

        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"] - 1,
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-stale-rev",
            },
        )
        _assert_status(s, 409, b, context="stale revision transition refusal")
        if "REVISION_CONFLICT" not in b:
            raise CutoverVerificationError(f"expected REVISION_CONFLICT, got {b!r}")

        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"] - 1,
                "TransferID": f"{transfer_id}-stale-fence",
            },
        )
        _assert_status(s, 409, b, context="stale fencing token transition refusal")
        if "STALE_CUTOVER_FENCE" not in b:
            raise CutoverVerificationError(f"expected STALE_CUTOVER_FENCE, got {b!r}")

        s, _, b = _http_request(
            f"{stack.go_url}/internal/action/dispatch",
            method="POST",
            token=internal_bearer,
            payload={"kind": "ExecuteRepair", "actionId": f"act-{domain}-1", "executionEpoch": 1},
        )
        _assert_status(s, 409, b, context="unfenced action dispatch refusal")
        if "FENCE_MISMATCH" not in b:
            raise CutoverVerificationError(f"expected FENCE_MISMATCH on unfenced action dispatch, got {b!r}")

        # Sign promotion artifact with real control-domain-promotion binary.
        cutover_file = artifacts_dir / "cutover.json"
        request_file = artifacts_dir / "request.json"
        promotion_file = artifacts_dir / "promotion.json"
        cutover_file.write_text(json.dumps(dual_cutover), encoding="utf-8")
        request_file.write_text(
            json.dumps(
                {
                    "domain": domain,
                    "transferId": transfer_id,
                    "toState": "go_authoritative",
                    "expectedRevision": dual_cutover["revision"],
                    "expectedEpoch": dual_cutover["epoch"],
                    "fencingToken": dual_cutover["fencingToken"],
                }
            ),
            encoding="utf-8",
        )
        promo_summary = _run_cli(
            promo_bin,
            [
                "-request",
                str(request_file),
                "-cutover",
                str(cutover_file),
                "-checkpoint",
                str(seeded["checkpointPath"]),
                "-output",
                str(promotion_file),
                "-fleet-id",
                FLEET_ID,
                "-environment",
                ENVIRONMENT,
                "-inventory-manifest-digest",
                import_result["manifestDigest"],
                "-inventory-source-digest",
                import_result["sourceDigest"],
            ],
            env={**os.environ, "DEEPSEEK_PROMOTION_PRIVATE_KEY_FILE": str(key_file)},
            context="control-domain-promotion sign",
        )
        promotion_bytes = promotion_file.read_bytes()
        transition_body = _build_signed_transition_body(
            domain=domain,
            to_state="go_authoritative",
            expected_revision=dual_cutover["revision"],
            expected_epoch=dual_cutover["epoch"],
            fencing_token=dual_cutover["fencingToken"],
            transfer_id=transfer_id,
            checkpoint=seeded["checkpoint"],
            promotion_bytes=promotion_bytes,
        )
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            raw_body=transition_body,
        )
        _assert_status(s, 200, b, context="signed transition to go_authoritative")
        promoted = _parse_json(b, context="promoted cutover")
        if promoted.get("state") != "go_authoritative" or promoted.get("owner") != "go":
            raise CutoverVerificationError(f"promotion did not yield go_authoritative: {promoted!r}")
        checks["promotion"] = {
            "artifactDigest": promo_summary.get("artifactDigest"),
            "revision": promoted["revision"],
            "epoch": promoted["epoch"],
            "fencingToken": promoted["fencingToken"],
        }

        # Exact replay is idempotent (200), conflicting transferId reuse fails closed (409).
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            raw_body=transition_body,
        )
        _assert_status(s, 200, b, context="idempotent transition replay")
        if _parse_json(b, context="idempotent replay") != promoted:
            raise CutoverVerificationError(f"idempotent transition replay drifted: {b!r}")
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "shadow",
                "ExpectedRevision": promoted["revision"],
                "ExpectedEpoch": promoted["epoch"],
                "FencingToken": promoted["fencingToken"],
                "TransferID": transfer_id,
            },
        )
        _assert_status(s, 409, b, context="conflicting transferId replay")
        if "CUTOVER_REPLAY_CONFLICT" not in b:
            raise CutoverVerificationError(f"expected CUTOVER_REPLAY_CONFLICT, got {b!r}")

        # Authenticated public edge checks & auth refusals.
        _assert_public_auth_refusals(stack.gateway_url, public_token, public_collection, write_method="POST")

        if domain == "policy":
            s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
            _assert_status(s, 200, b, context="list imported policies")
            policies = _parse_json(b, context="list policies").get("policies", [])
            if not any(p.get("policyId") == "p-legacy-1" and p.get("policyRevision") == 2 for p in policies):
                raise CutoverVerificationError(f"imported legacy policy missing or wrong revision: {policies!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}",
                method="POST",
                host="127.0.0.1",
                token=public_token,
                payload={
                    "policyId": "p-cutover-new",
                    "name": "Cutover Created Policy",
                    "enabled": True,
                    "protection": {"mode": "age-recipient", "recipients": [TEST_AGE_RECIPIENT]},
                },
            )
            _assert_status(s, 200, b, context="create policy over Rust->Go")
            if _parse_json(b, context="created policy").get("policyRevision") != 1:
                raise CutoverVerificationError(f"expected policyRevision 1 on create: {b!r}")

            # Duplicate create with same policyId must collide (409).
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}",
                method="POST",
                host="127.0.0.1",
                token=public_token,
                payload={"policyId": "p-cutover-new", "name": "Duplicate"},
            )
            _assert_status(s, 409, b, context="duplicate policy create")

            # Patch imported legacy policy (rev 2 -> 3).
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/p-legacy-1",
                method="PATCH",
                host="127.0.0.1",
                token=public_token,
                payload={"enabled": True, "name": "legacy-updated"},
            )
            _assert_status(s, 200, b, context="patch legacy policy")
            patched = _parse_json(b, context="patch legacy policy")
            if patched.get("policyRevision") != 3 or patched.get("enabled") is not True:
                raise CutoverVerificationError(f"unexpected patched policy: {patched!r}")

            # Create and delete transient policy + duplicate delete (404).
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}",
                method="POST",
                host="127.0.0.1",
                token=public_token,
                payload={"policyId": "p-cutover-del", "name": "Delete Me"},
            )
            _assert_status(s, 200, b, context="create transient policy")
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/p-cutover-del",
                method="DELETE",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="delete transient policy")
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/p-cutover-del",
                method="DELETE",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 404, b, context="duplicate delete transient policy")
        else:
            s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
            _assert_status(s, 200, b, context="list imported targets")
            listed_targets = _parse_json(b, context="list targets")
            targets = listed_targets.get("targets", [])
            health = listed_targets.get("health", [])
            if not any(t.get("targetId") == "t-legacy-1" for t in targets) or len(health) != 2:
                raise CutoverVerificationError(f"imported target/health missing: {listed_targets!r}")

            fs_target_1 = external_targets_dir / "fs-1"
            fs_target_del = external_targets_dir / "fs-del"
            fs_target_1.mkdir(parents=True, exist_ok=True)
            fs_target_del.mkdir(parents=True, exist_ok=True)

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}",
                method="POST",
                host="127.0.0.1",
                token=public_token,
                payload={"kind": "filesystem", "path": str(fs_target_1), "label": "Cutover FS 1"},
            )
            _assert_status(s, 200, b, context="create filesystem target")
            created_target = _parse_json(b, context="created target")
            t1_id = str(created_target.get("targetId") or "")
            if not t1_id.startswith("target_"):
                raise CutoverVerificationError(f"unexpected targetId: {created_target!r}")
            checks["createdTargetId"] = t1_id

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{t1_id}/probe",
                method="POST",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="probe filesystem target")
            if _parse_json(b, context="probe target").get("ready") is not True:
                raise CutoverVerificationError(f"expected probed target ready=true: {b!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{t1_id}/adopt",
                method="POST",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="adopt filesystem target")
            if _parse_json(b, context="adopt target").get("adopted") is not True:
                raise CutoverVerificationError(f"expected adopted=true: {b!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{t1_id}/activate",
                method="POST",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="activate filesystem target")
            if _parse_json(b, context="activate target").get("drainState") != "active":
                raise CutoverVerificationError(f"expected drainState=active: {b!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}",
                method="POST",
                host="127.0.0.1",
                token=public_token,
                payload={"kind": "filesystem", "path": str(fs_target_del), "label": "Delete FS"},
            )
            _assert_status(s, 200, b, context="create transient target")
            tdel_id = str(_parse_json(b, context="transient target").get("targetId") or "")
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{tdel_id}",
                method="DELETE",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="delete transient target")
            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{tdel_id}",
                method="DELETE",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 404, b, context="duplicate delete transient target")

    # Boot #3: restart persistence & post-restart writes, then rollback to shadow.
    with make_stack(3) as stack:
        writer_fences.append(stack.writer_fence)
        if writer_fences[-1] <= writer_fences[-2]:
            raise CutoverVerificationError(f"writer fence did not advance on boot #3: {writer_fences}")

        s, _, b = _http_request(
            f"{stack.gateway_url}/api/cutover/status?domain={domain}",
            host="127.0.0.1",
            token=public_token,
        )
        _assert_status(s, 200, b, context="post-restart cutover status")
        persisted_cutover = _parse_json(b, context="post-restart cutover status")
        if persisted_cutover.get("state") != "go_authoritative" or persisted_cutover.get("owner") != "go":
            raise CutoverVerificationError(f"go_authoritative did not persist across restart: {persisted_cutover!r}")

        if domain == "policy":
            s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
            _assert_status(s, 200, b, context="post-restart list policies")
            by_id = {p["policyId"]: p for p in _parse_json(b, context="post-restart policies").get("policies", [])}
            if "p-cutover-del" in by_id or by_id.get("p-legacy-1", {}).get("policyRevision") != 3 or "p-cutover-new" not in by_id:
                raise CutoverVerificationError(f"post-restart policy persistence mismatch: {by_id!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/p-cutover-new",
                method="PATCH",
                host="127.0.0.1",
                token=public_token,
                payload={"name": "Post-Restart Updated"},
            )
            _assert_status(s, 200, b, context="post-restart policy patch")
            if _parse_json(b, context="post-restart policy patch").get("policyRevision") != 2:
                raise CutoverVerificationError(f"expected policyRevision 2 after restart patch: {b!r}")
        else:
            t1_id = str(checks["createdTargetId"])
            s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
            _assert_status(s, 200, b, context="post-restart list targets")
            by_id = {t["targetId"]: t for t in _parse_json(b, context="post-restart targets").get("targets", [])}
            if "t-legacy-1" not in by_id or t1_id not in by_id or len(by_id) != 2:
                raise CutoverVerificationError(f"post-restart target persistence mismatch: {by_id!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}{public_collection}/{t1_id}/probe",
                method="POST",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context="post-restart target probe")

        # Rollback go_authoritative -> shadow without promotion artifact.
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "shadow",
                "ExpectedRevision": persisted_cutover["revision"],
                "ExpectedEpoch": persisted_cutover["epoch"],
                "FencingToken": persisted_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-rollback",
            },
        )
        _assert_status(s, 200, b, context="rollback to shadow")
        rolled_back = _parse_json(b, context="rollback response")
        if rolled_back.get("state") != "shadow" or rolled_back.get("owner") != "python" or rolled_back.get("previousOwner") != "go":
            raise CutoverVerificationError(f"unexpected rollback state: {rolled_back!r}")

        # Stale-epoch transition right after rollback must fail with STALE_EXECUTION_EPOCH.
        s, _, b = _http_request(
            f"{stack.go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload={
                "Domain": domain,
                "To": "dual_evaluate",
                "ExpectedRevision": rolled_back["revision"],
                "ExpectedEpoch": persisted_cutover["epoch"],
                "FencingToken": rolled_back["fencingToken"],
                "TransferID": f"{transfer_id}-post-rollback-stale",
            },
        )
        _assert_status(s, 409, b, context="post-rollback stale epoch transition")
        if "STALE_EXECUTION_EPOCH" not in b:
            raise CutoverVerificationError(f"expected STALE_EXECUTION_EPOCH after rollback, got {b!r}")

        # Public routes must immediately return 503 GO_CONTROL_NOT_AUTHORITATIVE after rollback.
        s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
        _assert_status(s, 503, b, context="public list immediately after rollback")
        s, _, b = _http_request(
            f"{stack.gateway_url}{public_collection}",
            method="POST",
            host="127.0.0.1",
            token=public_token,
            payload={"name": "post-rollback-refused"},
        )
        _assert_status(s, 503, b, context="public write immediately after rollback")

    # Boot #4: verify rolled-back state survives process restart.
    with make_stack(4) as stack:
        writer_fences.append(stack.writer_fence)
        if writer_fences[-1] <= writer_fences[-2]:
            raise CutoverVerificationError(f"writer fence did not advance on boot #4: {writer_fences}")
        s, _, b = _http_request(
            f"{stack.gateway_url}/api/cutover/status?domain={domain}",
            host="127.0.0.1",
            token=public_token,
        )
        _assert_status(s, 200, b, context="post-rollback restart cutover status")
        final_cutover = _parse_json(b, context="post-rollback restart cutover status")
        if final_cutover.get("state") != "shadow" or final_cutover.get("owner") != "python":
            raise CutoverVerificationError(f"rollback state did not persist across restart: {final_cutover!r}")
        s, _, b = _http_request(f"{stack.gateway_url}{public_collection}", host="127.0.0.1", token=public_token)
        _assert_status(s, 503, b, context="public list after rollback restart")
        checks["rollback"] = {
            "state": final_cutover["state"],
            "owner": final_cutover["owner"],
            "previousOwner": final_cutover["previousOwner"],
            "revision": final_cutover["revision"],
            "epoch": final_cutover["epoch"],
        }

    checks["writerFences"] = writer_fences
    checks["status"] = "PASS"
    return checks


def _snapshot_isolated_checkpoint(base_dir: Path) -> tuple[dict[str, Any], Path]:
    resolved_base = base_dir.resolve()
    control_dir = resolved_base / ".backup-control"
    control_db = control_dir / "control.sqlite3"
    checkpoint_path = resolved_base / "checkpoint.json"
    orig_dir = backup_control.CONTROL_DIR
    orig_db = backup_control.CONTROL_DB
    orig_mode = os.environ.get("DEEPSEEK_RUNTIME_MODE")
    orig_go_ctrl = os.environ.pop("DEEPSEEK_GO_CONTROL", None)
    try:
        backup_control.CONTROL_DIR = control_dir
        backup_control.CONTROL_DB = control_db
        os.environ["DEEPSEEK_RUNTIME_MODE"] = "python_authoritative"
        backup_control_authority.configure_authority_anchor_roots(None)
        backup_control_authority.configure_authority_anchor_stores(None)
        backup_control.list_policies()
        checkpoint = backup_control_authority.snapshot_authority_from_control_db()
        backup_control_authority.record_local_authority_head(checkpoint)
        checkpoint_path.write_text(
            json.dumps(checkpoint, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n",
            encoding="utf-8",
            newline="\n",
        )
        return checkpoint, checkpoint_path
    finally:
        backup_control.CONTROL_DIR = orig_dir
        backup_control.CONTROL_DB = orig_db
        if orig_mode is None:
            os.environ.pop("DEEPSEEK_RUNTIME_MODE", None)
        else:
            os.environ["DEEPSEEK_RUNTIME_MODE"] = orig_mode
        if orig_go_ctrl is not None:
            os.environ["DEEPSEEK_GO_CONTROL"] = orig_go_ctrl


def _assert_promotion_refusals(
    go_url: str,
    internal_bearer: str,
    domain: str,
    dual_cutover: dict[str, Any],
    transfer_id: str,
    checkpoint: dict[str, Any],
) -> None:
    for label, payload, expected_code in (
        (
            "unsigned promotion",
            {
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-unsigned",
                "Authority": checkpoint,
            },
            "PROMOTION_ARTIFACT_INVALID",
        ),
        (
            "stale epoch",
            {
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"] - 1,
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-stale-epoch",
            },
            "STALE_EXECUTION_EPOCH",
        ),
        (
            "stale revision",
            {
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"] - 1,
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"],
                "TransferID": f"{transfer_id}-stale-rev",
            },
            "REVISION_CONFLICT",
        ),
        (
            "stale fencing token",
            {
                "Domain": domain,
                "To": "go_authoritative",
                "ExpectedRevision": dual_cutover["revision"],
                "ExpectedEpoch": dual_cutover["epoch"],
                "FencingToken": dual_cutover["fencingToken"] - 1,
                "TransferID": f"{transfer_id}-stale-fence",
            },
            "STALE_CUTOVER_FENCE",
        ),
    ):
        s, _, b = _http_request(
            f"{go_url}/internal/cutover/transition",
            method="POST",
            token=internal_bearer,
            payload=payload,
        )
        _assert_status(s, 409, b, context=f"{domain} {label} refusal")
        if expected_code not in b:
            raise CutoverVerificationError(f"{domain} {label}: expected {expected_code}, got {b!r}")


def verify_control_domains_lifecycle(
    *,
    domains: tuple[str, ...],
    binaries_dir: Path,
    static_dir: Path,
    scratch_root: Path,
    windows: bool,
) -> dict[str, Any]:
    lifecycle_root = (scratch_root / "control-lifecycle").resolve()
    python_dir = lifecycle_root / "python-source"
    go_store_dir = lifecycle_root / "go-control"
    runtime_root = lifecycle_root / "runtime-root"
    sys_temp_dir = lifecycle_root / "sys-temp"
    artifacts_dir = lifecycle_root / "artifacts"
    logs_dir = lifecycle_root / "logs"
    for directory in (python_dir, go_store_dir, runtime_root, sys_temp_dir, artifacts_dir, logs_dir):
        directory.mkdir(parents=True, exist_ok=True)

    promo_bin = binaries_dir / _executable_name("control-domain-promotion", windows=windows)
    checkpoint, checkpoint_path = _snapshot_isolated_checkpoint(python_dir)
    key_file = artifacts_dir / "promotion.seed"
    promotion_public_key, signer_key_id = _derive_promotion_keypair(promo_bin, key_file)
    mutation_seed, mutation_public_key, mutation_signer_key_id = _derive_ed25519_signer()
    internal_bearer = secrets.token_hex(24)
    public_token = secrets.token_hex(16)

    def make_stack(cycle: int) -> _NativeStack:
        return _NativeStack(
            binaries_dir=binaries_dir,
            static_dir=static_dir,
            go_store_dir=go_store_dir,
            runtime_root=runtime_root,
            sys_temp_dir=sys_temp_dir,
            internal_bearer=internal_bearer,
            public_token=public_token,
            promotion_public_key=promotion_public_key,
            owner=f"cutover-batch-boot-{cycle}",
            windows=windows,
            log_dir=logs_dir / f"boot-{cycle}",
            mutation_signer_public_key=mutation_public_key,
        )

    writer_fences: list[int] = []
    domain_results: dict[str, Any] = {}
    mutated_records: dict[str, str] = {}
    public_surface_checks: dict[str, Any] = {}

    # Boot #1: claim authority, verify public Go control surface, promote & mutate/fence all 10 domains.
    with make_stack(1) as stack:
        writer_fences.append(stack.writer_fence)

        # Public Go control surface checks & unauthenticated refusal through Rust gateway -> Go deepseekd.
        s, _, b = _http_request(f"{stack.gateway_url}/api/control/status", host="127.0.0.1")
        _assert_status(s, 401, b, context="public /api/control/status without bearer")
        s, _, b = _http_request(f"{stack.gateway_url}/api/config", host="127.0.0.1", token=public_token)
        _assert_status(s, 200, b, context="public /api/config")
        cfg_body = _parse_json(b, context="public /api/config")
        if not isinstance(cfg_body.get("models"), list) or not str(cfg_body.get("version") or "").strip():
            raise CutoverVerificationError(f"public /api/config missing version/models: {b!r}")
        s, _, b = _http_request(f"{stack.gateway_url}/api/control/status", host="127.0.0.1", token=public_token)
        _assert_status(s, 200, b, context="public /api/control/status")
        ctrl_status = _parse_json(b, context="public /api/control/status")
        if ctrl_status.get("mode") != "authoritative" or ctrl_status.get("mutationAuthority") != "go":
            raise CutoverVerificationError(f"unexpected /api/control/status payload: {ctrl_status!r}")
        s, _, b = _http_request(f"{stack.gateway_url}/api/a2a", host="127.0.0.1", token=public_token)
        _assert_status(s, 200, b, context="public /api/a2a")
        a2a_body = _parse_json(b, context="public /api/a2a")
        if a2a_body.get("ok") is not True or not isinstance(a2a_body.get("a2a"), dict):
            raise CutoverVerificationError(f"unexpected /api/a2a payload: {a2a_body!r}")
        public_surface_checks = {
            "unauthenticatedRefused": True,
            "configOk": True,
            "controlStatusMode": ctrl_status.get("mode"),
            "controlStatusAuthority": ctrl_status.get("mutationAuthority"),
            "a2aOk": True,
        }

        s, _, b = _http_request(
            f"{stack.go_url}/internal/authority/claim",
            method="POST",
            token=internal_bearer,
            payload=checkpoint,
        )
        _assert_status(s, 200, b, context="batch first authority claim")
        if not _parse_json(b, context="batch authority claim").get("advanced"):
            raise CutoverVerificationError(f"expected batch first authority claim advanced=true: {b!r}")
        s, _, b = _http_request(
            f"{stack.go_url}/internal/authority/claim",
            method="POST",
            token=internal_bearer,
            payload=checkpoint,
        )
        _assert_status(s, 200, b, context="batch duplicate authority claim")
        if _parse_json(b, context="batch duplicate authority claim").get("advanced") is not False:
            raise CutoverVerificationError(f"expected batch duplicate authority claim advanced=false: {b!r}")

        for domain in domains:
            transfer_id = f"cutover-batch-{domain}-1"
            s, _, b = _http_request(f"{stack.go_url}/internal/cutover/status?domain={domain}", token=internal_bearer)
            _assert_status(s, 200, b, context=f"{domain} initial status")
            idle = _parse_json(b, context=f"{domain} initial status")
            if idle.get("state") != "shadow":
                raise CutoverVerificationError(f"{domain} expected shadow, got {idle!r}")

            if domain not in FENCED_ADDITIONAL_DOMAINS:
                _, pre_apply_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-pre-{domain}-1",
                    execution_epoch=idle["epoch"] + 1,
                    revision=idle["revision"],
                    fencing_token=idle["fencingToken"],
                    operation_id=secrets.token_hex(32),
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=f"rec-{domain}-pre",
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "pre-promotion", "seq": 0},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=pre_apply_bytes,
                )
                _assert_status(s, 409, b, context=f"{domain} pre-promotion apply refusal")
                if "CUTOVER_NOT_AUTHORIZED" not in b:
                    raise CutoverVerificationError(f"{domain} expected CUTOVER_NOT_AUTHORIZED before promotion, got {b!r}")

            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                payload={
                    "Domain": domain,
                    "To": "dual_evaluate",
                    "ExpectedRevision": idle["revision"],
                    "ExpectedEpoch": idle["epoch"],
                    "FencingToken": idle["fencingToken"],
                    "TransferID": f"{transfer_id}-dual",
                },
            )
            _assert_status(s, 200, b, context=f"{domain} shadow -> dual_evaluate")
            dual_cutover = _parse_json(b, context=f"{domain} dual_evaluate")

            _assert_promotion_refusals(stack.go_url, internal_bearer, domain, dual_cutover, transfer_id, checkpoint)

            cutover_file = artifacts_dir / f"{domain}-cutover.json"
            request_file = artifacts_dir / f"{domain}-request.json"
            promotion_file = artifacts_dir / f"{domain}-promotion.json"
            cutover_file.write_text(json.dumps(dual_cutover), encoding="utf-8")
            request_file.write_text(
                json.dumps(
                    {
                        "domain": domain,
                        "transferId": transfer_id,
                        "toState": "go_authoritative",
                        "expectedRevision": dual_cutover["revision"],
                        "expectedEpoch": dual_cutover["epoch"],
                        "fencingToken": dual_cutover["fencingToken"],
                    }
                ),
                encoding="utf-8",
            )
            promo_summary = _run_cli(
                promo_bin,
                [
                    "-request",
                    str(request_file),
                    "-cutover",
                    str(cutover_file),
                    "-checkpoint",
                    str(checkpoint_path),
                    "-output",
                    str(promotion_file),
                    "-fleet-id",
                    FLEET_ID,
                    "-environment",
                    ENVIRONMENT,
                ],
                env={**os.environ, "DEEPSEEK_PROMOTION_PRIVATE_KEY_FILE": str(key_file)},
                context=f"control-domain-promotion sign ({domain})",
            )
            transition_body = _build_signed_transition_body(
                domain=domain,
                to_state="go_authoritative",
                expected_revision=dual_cutover["revision"],
                expected_epoch=dual_cutover["epoch"],
                fencing_token=dual_cutover["fencingToken"],
                transfer_id=transfer_id,
                checkpoint=checkpoint,
                promotion_bytes=promotion_file.read_bytes(),
            )
            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                raw_body=transition_body,
            )
            _assert_status(s, 200, b, context=f"{domain} signed go_authoritative")
            promoted = _parse_json(b, context=f"{domain} promoted")
            if promoted.get("state") != "go_authoritative" or promoted.get("owner") != "go":
                raise CutoverVerificationError(f"{domain} did not promote to go_authoritative: {promoted!r}")

            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                raw_body=transition_body,
            )
            _assert_status(s, 200, b, context=f"{domain} idempotent replay")
            if _parse_json(b, context=f"{domain} idempotent replay") != promoted:
                raise CutoverVerificationError(f"{domain} idempotent replay drifted: {b!r}")

            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                payload={
                    "Domain": domain,
                    "To": "shadow",
                    "ExpectedRevision": promoted["revision"],
                    "ExpectedEpoch": promoted["epoch"],
                    "FencingToken": promoted["fencingToken"],
                    "TransferID": transfer_id,
                },
            )
            _assert_status(s, 409, b, context=f"{domain} conflicting transferId replay")
            if "CUTOVER_REPLAY_CONFLICT" not in b:
                raise CutoverVerificationError(f"{domain} expected CUTOVER_REPLAY_CONFLICT, got {b!r}")

            s, _, b = _http_request(
                f"{stack.gateway_url}/api/cutover/status?domain={domain}",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context=f"{domain} public cutover status")
            pub_rec = _parse_json(b, context=f"{domain} public cutover status")
            if pub_rec.get("state") != "go_authoritative" or pub_rec.get("owner") != "go":
                raise CutoverVerificationError(f"{domain} public cutover status mismatch: {pub_rec!r}")

            domain_entry: dict[str, Any] = {
                "transferId": transfer_id,
                "artifactDigest": promo_summary.get("artifactDigest"),
                "promotedRevision": promoted["revision"],
                "promotedEpoch": promoted["epoch"],
                "promotedFencingToken": promoted["fencingToken"],
            }

            if domain in FENCED_ADDITIONAL_DOMAINS:
                _, fenced_apply_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-fenced-{domain}-1",
                    execution_epoch=promoted["epoch"] + 1,
                    revision=promoted["revision"],
                    fencing_token=promoted["fencingToken"],
                    operation_id=secrets.token_hex(32),
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=f"rec-{domain}-fenced",
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "fenced-check", "seq": 1},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=fenced_apply_bytes,
                )
                _assert_status(s, 409, b, context=f"{domain} fenced domain apply refusal")
                if "MUTATION_REQUEST_DOMAIN_FENCED" not in b:
                    raise CutoverVerificationError(f"{domain} expected MUTATION_REQUEST_DOMAIN_FENCED, got {b!r}")

                s, _, b = _http_request(
                    f"{stack.go_url}/internal/action/dispatch",
                    method="POST",
                    token=internal_bearer,
                    payload={"kind": "ExecuteRepair", "actionId": f"act-batch-{domain}-1", "executionEpoch": 1},
                )
                _assert_status(s, 409, b, context=f"{domain} unfenced action dispatch refusal")
                if "FENCE_MISMATCH" not in b:
                    raise CutoverVerificationError(f"{domain} expected FENCE_MISMATCH on dispatch, got {b!r}")
                domain_entry["fencedDomainRefused"] = True
                domain_entry["unfencedDispatchRefused"] = True
            else:
                op_id = secrets.token_hex(32)
                record_id = f"rec-{domain}-1"
                _, apply_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-apply-{domain}-1",
                    execution_epoch=promoted["epoch"] + 1,
                    revision=promoted["revision"],
                    fencing_token=promoted["fencingToken"],
                    operation_id=op_id,
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=record_id,
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "cutover-verify", "seq": 1},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=apply_bytes,
                )
                _assert_status(s, 200, b, context=f"{domain} signed ApplyMutation")
                applied = _parse_json(b, context=f"{domain} ApplyMutation result")
                if applied.get("status") != "APPLIED" or applied.get("operationId") != op_id or applied.get("domain") != domain:
                    raise CutoverVerificationError(f"{domain} unexpected ApplyMutation result: {applied!r}")

                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=apply_bytes,
                )
                _assert_status(s, 200, b, context=f"{domain} ApplyMutation idempotent replay")
                replayed = _parse_json(b, context=f"{domain} ApplyMutation replay")
                if replayed.get("status") != "ALREADY_APPLIED" or replayed.get("operationId") != op_id:
                    raise CutoverVerificationError(f"{domain} expected ALREADY_APPLIED on replay: {replayed!r}")

                _, conflict_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-apply-{domain}-1",
                    execution_epoch=promoted["epoch"] + 1,
                    revision=promoted["revision"],
                    fencing_token=promoted["fencingToken"],
                    operation_id=op_id,
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=record_id,
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "cutover-verify", "seq": 2},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=conflict_bytes,
                )
                _assert_status(s, 409, b, context=f"{domain} ApplyMutation conflicting replay")
                if "MUTATION_REQUEST_REPLAY_CONFLICT" not in b:
                    raise CutoverVerificationError(f"{domain} expected MUTATION_REQUEST_REPLAY_CONFLICT, got {b!r}")

                _, stale_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-stale-{domain}-1",
                    execution_epoch=promoted["epoch"] - 1,
                    revision=promoted["revision"],
                    fencing_token=promoted["fencingToken"],
                    operation_id=secrets.token_hex(32),
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=f"rec-{domain}-stale",
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "stale-epoch", "seq": 1},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=stale_bytes,
                )
                _assert_status(s, 409, b, context=f"{domain} ApplyMutation stale epoch")
                if "STALE_EXECUTION_EPOCH" not in b:
                    raise CutoverVerificationError(f"{domain} expected STALE_EXECUTION_EPOCH on ApplyMutation, got {b!r}")

                tampered_doc, _ = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-tamper-{domain}-1",
                    execution_epoch=promoted["epoch"] + 1,
                    revision=promoted["revision"],
                    fencing_token=promoted["fencingToken"],
                    operation_id=secrets.token_hex(32),
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=f"rec-{domain}-tamper",
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "tamper-sig", "seq": 1},
                )
                orig_sig = str(tampered_doc["signature"])
                tampered_doc["signature"] = ("B" if orig_sig[0] != "B" else "C") + orig_sig[1:]
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=_canonical_signing_json(tampered_doc),
                )
                _assert_status(s, 409, b, context=f"{domain} ApplyMutation tampered signature")
                if "MUTATION_REQUEST_SIGNATURE_INVALID" not in b:
                    raise CutoverVerificationError(f"{domain} expected MUTATION_REQUEST_SIGNATURE_INVALID, got {b!r}")

                mutated_records[domain] = record_id
                domain_entry["mutation"] = {
                    "operationId": op_id,
                    "recordId": record_id,
                    "prePromotionRefused": True,
                    "replayIdempotent": True,
                    "conflictRefused": True,
                    "staleEpochRefused": True,
                    "tamperedSignatureRefused": True,
                }

            domain_results[domain] = domain_entry

    # Boot #2: verify go_authoritative & mutated records persist across restart, then roll back to shadow.
    with make_stack(2) as stack:
        writer_fences.append(stack.writer_fence)
        if writer_fences[-1] <= writer_fences[-2]:
            raise CutoverVerificationError(f"batch writer fence did not advance on boot #2: {writer_fences}")

        s, _, b = _http_request(f"{stack.go_url}/internal/shadow/snapshot", token=internal_bearer)
        _assert_status(s, 200, b, context="boot #2 internal shadow snapshot")
        snapshot_records = {
            (str(rec.get("domain")), str(rec.get("id"))): rec
            for rec in _parse_json(b, context="boot #2 snapshot").get("records", [])
            if isinstance(rec, dict)
        }
        for domain, record_id in mutated_records.items():
            rec = snapshot_records.get((domain, record_id))
            if rec is None or rec.get("revision") != 1 or rec.get("state") != DOMAIN_INITIAL_STATE[domain]:
                raise CutoverVerificationError(f"{domain} mutated record {record_id} missing after restart: {rec!r}")
            domain_results[domain]["persistedAfterRestart"] = True

        for domain in domains:
            s, _, b = _http_request(
                f"{stack.gateway_url}/api/cutover/status?domain={domain}",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context=f"{domain} post-restart status")
            persisted = _parse_json(b, context=f"{domain} post-restart status")
            if persisted.get("state") != "go_authoritative" or persisted.get("owner") != "go":
                raise CutoverVerificationError(f"{domain} go_authoritative did not persist across restart: {persisted!r}")

            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                payload={
                    "Domain": domain,
                    "To": "shadow",
                    "ExpectedRevision": persisted["revision"],
                    "ExpectedEpoch": persisted["epoch"],
                    "FencingToken": persisted["fencingToken"],
                    "TransferID": f"cutover-batch-{domain}-rollback",
                },
            )
            _assert_status(s, 200, b, context=f"{domain} rollback to shadow")
            rolled = _parse_json(b, context=f"{domain} rollback")
            if rolled.get("state") != "shadow" or rolled.get("owner") != "python" or rolled.get("previousOwner") != "go":
                raise CutoverVerificationError(f"{domain} unexpected rollback state: {rolled!r}")

            s, _, b = _http_request(
                f"{stack.go_url}/internal/cutover/transition",
                method="POST",
                token=internal_bearer,
                payload={
                    "Domain": domain,
                    "To": "dual_evaluate",
                    "ExpectedRevision": rolled["revision"],
                    "ExpectedEpoch": persisted["epoch"],
                    "FencingToken": rolled["fencingToken"],
                    "TransferID": f"cutover-batch-{domain}-stale-after-rollback",
                },
            )
            _assert_status(s, 409, b, context=f"{domain} post-rollback stale epoch")
            if "STALE_EXECUTION_EPOCH" not in b:
                raise CutoverVerificationError(f"{domain} expected STALE_EXECUTION_EPOCH after rollback, got {b!r}")

            if domain in mutated_records:
                _, post_rb_bytes = _sign_control_mutation_v2(
                    seed=mutation_seed,
                    public_key=mutation_public_key,
                    domain=domain,
                    action_id=f"act-post-rb-{domain}-1",
                    execution_epoch=rolled["epoch"] + 1,
                    revision=rolled["revision"],
                    fencing_token=rolled["fencingToken"],
                    operation_id=secrets.token_hex(32),
                    request_id=secrets.token_hex(32),
                    nonce=secrets.token_hex(32),
                    record_id=f"rec-{domain}-post-rollback",
                    record_revision=1,
                    state=DOMAIN_INITIAL_STATE[domain],
                    record_payload={"domain": domain, "kind": "post-rollback", "seq": 1},
                )
                s, _, b = _http_request(
                    f"{stack.go_url}/internal/mutation/apply",
                    method="POST",
                    token=internal_bearer,
                    raw_body=post_rb_bytes,
                )
                _assert_status(s, 409, b, context=f"{domain} post-rollback apply refusal")
                if "CUTOVER_NOT_AUTHORIZED" not in b:
                    raise CutoverVerificationError(f"{domain} expected CUTOVER_NOT_AUTHORIZED after rollback, got {b!r}")
                domain_results[domain]["postRollbackApplyRefused"] = True

    # Boot #3: verify rollback persists across restart.
    with make_stack(3) as stack:
        writer_fences.append(stack.writer_fence)
        if writer_fences[-1] <= writer_fences[-2]:
            raise CutoverVerificationError(f"batch writer fence did not advance on boot #3: {writer_fences}")
        for domain in domains:
            s, _, b = _http_request(
                f"{stack.gateway_url}/api/cutover/status?domain={domain}",
                host="127.0.0.1",
                token=public_token,
            )
            _assert_status(s, 200, b, context=f"{domain} post-rollback restart status")
            final = _parse_json(b, context=f"{domain} post-rollback restart status")
            if final.get("state") != "shadow" or final.get("owner") != "python":
                raise CutoverVerificationError(f"{domain} rollback did not persist across restart: {final!r}")
            domain_results[domain]["rollback"] = {
                "state": final["state"],
                "owner": final["owner"],
                "previousOwner": final["previousOwner"],
                "revision": final["revision"],
                "epoch": final["epoch"],
            }

    return {
        "status": "PASS",
        "signerKeyId": signer_key_id,
        "mutationSignerKeyId": mutation_signer_key_id,
        "publicSurface": public_surface_checks,
        "writerFences": writer_fences,
        "domains": domain_results,
    }


def verify_all(
    *,
    binaries_dir: Path,
    static_dir: Path,
    domains: tuple[str, ...],
    windows: bool,
    include_all_control_domains: bool = False,
) -> dict[str, Any]:
    resolved_bins = binaries_dir.resolve()
    resolved_static = static_dir.resolve()
    if not (resolved_static / "ui" / "index.html").is_file():
        raise CutoverVerificationError(f"missing built frontend static/ui/index.html under {resolved_static}")
    required = ("deepseekd", "deepseek-gateway", "control-inventory-import", "control-domain-promotion")
    for stem in required:
        candidate = resolved_bins / _executable_name(stem, windows=windows)
        if not candidate.is_file():
            raise CutoverVerificationError(f"missing required native binary: {candidate}")

    version = (PROJECT_ROOT / "VERSION").read_text(encoding="utf-8").strip()
    results: dict[str, Any] = {}
    additional: dict[str, Any] | None = None
    with tempfile.TemporaryDirectory(prefix="native-cutover-verify-", ignore_cleanup_errors=True) as tmp_str:
        scratch_root = Path(tmp_str).resolve()
        for domain in domains:
            results[domain] = verify_domain(
                domain,
                binaries_dir=resolved_bins,
                static_dir=resolved_static,
                scratch_root=scratch_root,
                windows=windows,
            )
        if include_all_control_domains:
            additional = verify_control_domains_lifecycle(
                domains=ADDITIONAL_CONTROL_DOMAINS,
                binaries_dir=resolved_bins,
                static_dir=resolved_static,
                scratch_root=scratch_root,
                windows=windows,
            )

    report: dict[str, Any] = {
        "schema": REPORT_SCHEMA,
        "status": "PASS",
        "completedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "sourceContext": _load_source_context(version),
        "domains": results,
    }
    if additional is not None:
        report["additionalControlDomains"] = additional
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify real-process Go control-domain cutover end to end")
    parser.add_argument("--binaries-dir", required=True, type=Path)
    parser.add_argument("--static-dir", type=Path, default=PROJECT_ROOT / "static")
    parser.add_argument("--domains", default="policy,target")
    parser.add_argument("--include-all-control-domains", action="store_true")
    parser.add_argument("--windows", action="store_true", default=os.name == "nt")
    parser.add_argument("--posix", action="store_true")
    parser.add_argument("--out", required=True, type=Path)
    parsed = parser.parse_args(argv)

    domains = tuple(part.strip() for part in parsed.domains.split(",") if part.strip())
    if not domains or any(item not in SUPPORTED_DOMAINS for item in domains):
        print(f"invalid --domains {parsed.domains!r}; expected subset of {SUPPORTED_DOMAINS}", file=sys.stderr)
        return 1

    windows_mode = False if parsed.posix else bool(parsed.windows)
    try:
        report = verify_all(
            binaries_dir=parsed.binaries_dir,
            static_dir=parsed.static_dir,
            domains=domains,
            windows=windows_mode,
            include_all_control_domains=bool(parsed.include_all_control_domains),
        )
    except (CutoverVerificationError, OSError, ValueError, subprocess.SubprocessError) as exc:
        print(f"control-domain cutover verification failed: {exc}", file=sys.stderr)
        return 1

    parsed.out.parent.mkdir(parents=True, exist_ok=True)
    parsed.out.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    print(json.dumps({"status": report["status"], "domains": list(report["domains"]), "out": str(parsed.out)}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

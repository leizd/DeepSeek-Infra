"""Native S4c backup-target ownership checks.

The Python oracle for backup-target lifecycle management (``backup_targets``) was
retired in Wave 2 and archived under the tag ``archive/python-oracle-<VERSION>``. Native
behaviour is pinned by the Rust unit and integration tests in
``rust/crates/deepseek-gateway`` and the Go control-plane tests under ``go/``, plus the
frozen vectors under ``compat/native-runtime/``.

What remains here:

* the writer-denial contract for the ``target`` / ``target_registry`` Go control
  domains, still enforced by ``deepseek_infra.infra.native_runtime.authority``;
* a source-level alignment check that the Rust gateway registers the backup-target
  routes, the Go public API exposes the target handlers, and no backup-target route is
  left in the Python-only inventory.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from deepseek_infra.infra.native_runtime.authority import (
    GO_CONTROL_DOMAINS,
    PythonWriterMechanicallyDeniedError,
    assert_python_writer_allowed,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_TARGET_ROUTES = REPO_ROOT / "rust/crates/deepseek-gateway/src/backup_target_routes.rs"
RUST_GATEWAY_LIB = REPO_ROOT / "rust/crates/deepseek-gateway/src/lib.rs"
GO_PUBLIC = REPO_ROOT / "go/internal/api/public.go"
GO_TARGET_WRITES = REPO_ROOT / "go/internal/api/backup_target_writes.go"
INVENTORY_SNAPSHOT = REPO_ROOT / "release/production_runtime_inventory_v1.json"


def test_python_target_domain_fenced_under_go_authoritative_and_python_disabled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    for domain in ("target", "target_registry"):
        assert domain in GO_CONTROL_DOMAINS
        for mode in ("go_authoritative", "python_disabled"):
            monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", mode)
            with pytest.raises(PythonWriterMechanicallyDeniedError):
                assert_python_writer_allowed(domain)
        monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_authoritative")
        assert_python_writer_allowed(domain)


def test_s4c_target_routes_registered_and_removed_from_python_only_inventory() -> None:
    rust_src = RUST_TARGET_ROUTES.read_text(encoding="utf-8")
    lib_src = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    go_public_src = GO_PUBLIC.read_text(encoding="utf-8")
    inventory = json.loads(INVENTORY_SNAPSHOT.read_text(encoding="utf-8"))

    assert ".merge(backup_target_routes::router())" in lib_src
    for route_path in (
        "/api/workspace/backup-targets",
        "/api/workspace/backup-targets/register-new",
        "/api/workspace/backup-targets/:target_id",
        "/api/workspace/backup-targets/:target_id/adopt",
        "/api/workspace/backup-targets/:target_id/activate",
        "/api/workspace/backup-targets/:target_id/probe",
    ):
        assert f'"{route_path}"' in rust_src

    assert "backupTargetsCreate" in go_public_src
    assert "backupTargetsList" in go_public_src
    assert "backupTargetsDispatch" in go_public_src

    go_target_writes = GO_TARGET_WRITES.read_text(encoding="utf-8")
    assert "NATIVE_BACKUP_TARGET_S3_UNMIGRATED" not in go_target_writes
    assert "blocked-s3-unmigrated" not in go_target_writes

    python_only_targets = {
        (item["method"], item["path"])
        for item in inventory.get("http_routes_only_on_python", [])
        if str(item.get("path", "")).startswith("/api/workspace/backup-targets")
    }
    assert python_only_targets == set()

"""Static parity checks for the native backup-retention and authority-retention routes.

The Python oracle for retention (``backup_retention``, ``authority_retention``,
``backups``) was retired in Wave 2 and archived under the tag
``archive/python-oracle-<VERSION>``. Native behaviour is pinned by the Rust unit and
integration tests in ``rust/crates/deepseek-gateway`` plus the frozen vectors under
``compat/native-runtime/``.

What remains here is a source-level alignment check: the gateway declares the two
Rust-owned retention store domains, registers the preview / apply / compact routes, and
carries the ``NATIVE_*_WRITE_NOT_OWNED`` error codes that refuse writes unless
``DEEPSEEK_RUNTIME_MODE=python_disabled``.
"""

from __future__ import annotations

import json
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_GATEWAY_LIB = REPO_ROOT / "rust/crates/deepseek-gateway/src/lib.rs"
RUST_BACKUP_RETENTION_ROUTES = REPO_ROOT / "rust/crates/deepseek-gateway/src/backup_retention_routes.rs"
RUST_AUTHORITY_RETENTION_ROUTES = REPO_ROOT / "rust/crates/deepseek-gateway/src/authority_retention_routes.rs"
OWNERSHIP_CONTRACT = REPO_ROOT / "release/native_runtime_ownership_v1.json"


def test_rust_s3_routes_and_declared_domains_alignment() -> None:
    lib_source = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    assert '"backup_retention_store"' in lib_source
    assert '"authority_retention_store"' in lib_source

    ownership = json.loads(OWNERSHIP_CONTRACT.read_text(encoding="utf-8"))
    domain_ids = {item["id"] for item in ownership["domains"]}
    assert "backup_retention_store" in domain_ids
    assert "authority_retention_store" in domain_ids

    backup_src = RUST_BACKUP_RETENTION_ROUTES.read_text(encoding="utf-8")
    for required in (
        "/api/workspace/retention/preview",
        "/api/workspace/retention/apply",
        "NATIVE_BACKUP_RETENTION_WRITE_NOT_OWNED",
        "NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED",
        "NATIVE_BACKUP_DR_LEDGER_WRITE_NOT_OWNED",
        "retention_runs",
    ):
        assert required in backup_src

    auth_src = RUST_AUTHORITY_RETENTION_ROUTES.read_text(encoding="utf-8")
    for required in (
        "/api/workspace/authority/retention/policy",
        "/api/workspace/authority/history-snapshot",
        "/api/workspace/authority/retention/explain",
        "/api/workspace/authority/retention/plan",
        "/api/workspace/authority/retention/compact",
        "NATIVE_AUTHORITY_RETENTION_WRITE_NOT_OWNED",
        "control_authority_mutations",
    ):
        assert required in auth_src

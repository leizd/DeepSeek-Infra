"""Static parity checks for the native S4a/S4b backup drain, continuity and rebalance routes.

The Python oracle for these stores (``backup_drain``, ``backup_write_continuity``,
``backup_replication``) was retired in Wave 2 and archived under the tag
``archive/python-oracle-<VERSION>``. Native behaviour is pinned by the Rust unit and
integration tests in ``rust/crates/deepseek-gateway`` plus the frozen vectors under
``compat/native-runtime/``.

What remains here is a source-level alignment check: the gateway declares the three
Rust-owned store domains, registers the drain / continuity / rebalance write routes,
and carries the ``NATIVE_*_WRITE_NOT_OWNED`` error codes that refuse writes unless
``DEEPSEEK_RUNTIME_MODE=python_disabled``.
"""

from __future__ import annotations

import json
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_GATEWAY_LIB = REPO_ROOT / "rust/crates/deepseek-gateway/src/lib.rs"
OWNERSHIP_CONTRACT = REPO_ROOT / "release/native_runtime_ownership_v1.json"


def test_rust_s4a_s4b_routes_and_declared_domains_alignment() -> None:
    lib_source = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    ownership = json.loads(OWNERSHIP_CONTRACT.read_text(encoding="utf-8"))
    domain_ids = {item["id"] for item in ownership["domains"]}

    for store_id in (
        "backup_drain_store",
        "backup_write_continuity_store",
        "backup_replication_store",
    ):
        assert f'"{store_id}"' in lib_source
        assert store_id in domain_ids

    checks = {
        "backup_recovery_identity_routes.rs": ["/api/workspace/backups/recovery-identities"],
        "backup_policy_routes.rs": ["/api/workspace/backup-policies/:policy_id"],
        "backup_drain_routes.rs": [
            "/api/workspace/backup-targets/:target_id/drain",
            "/api/workspace/backup-targets/:target_id/drain/cancel",
            "NATIVE_BACKUP_DRAIN_WRITE_NOT_OWNED",
        ],
        "backup_continuity_routes.rs": [
            "/api/workspace/backup-policies/:policy_id/continuity",
            "/api/workspace/backup-policies/:policy_id/promote-primary",
            "NATIVE_BACKUP_WRITE_CONTINUITY_WRITE_NOT_OWNED",
        ],
        "backup_rebalance_routes.rs": [
            "/api/workspace/backup-rebalances",
            "NATIVE_BACKUP_REPLICATION_WRITE_NOT_OWNED",
        ],
    }
    for filename, markers in checks.items():
        text = (REPO_ROOT / "rust/crates/deepseek-gateway/src" / filename).read_text(encoding="utf-8")
        for marker in markers:
            assert marker in text, f"{marker} missing from {filename}"

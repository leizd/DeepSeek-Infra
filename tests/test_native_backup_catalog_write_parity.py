"""Static parity checks for the native backup catalog / DR-ledger write routes.

The Python oracle for backup catalog writes (``backup_catalog``, ``backup_dr_ledger``,
``backup_scrub``, ``backup_writer_lease``, ``backups``) was retired in Wave 2 and
archived under the tag ``archive/python-oracle-<VERSION>``. Native behaviour is pinned by
the Rust unit and integration tests in ``rust/crates/deepseek-gateway`` and
``rust/crates/deepseek-policy`` plus the frozen vectors under ``compat/native-runtime/``.

What remains here are source-level alignment checks: the gateway declares the Rust-owned
store domains, registers the write routes, and carries the ``NATIVE_*_WRITE_NOT_OWNED``
error codes that refuse writes unless ``DEEPSEEK_RUNTIME_MODE=python_disabled``.
"""

from __future__ import annotations

from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_GATEWAY_LIB = REPO_ROOT / "rust/crates/deepseek-gateway/src/lib.rs"
RUST_WRITE_ROUTES = REPO_ROOT / "rust/crates/deepseek-gateway/src/backup_catalog_write_routes.rs"
RUST_UNLOCK_MOD = REPO_ROOT / "rust/crates/deepseek-policy/src/backup_unlock.rs"


def test_rust_s2_write_routes_and_declared_domains_alignment() -> None:
    lib_source = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    assert '"backup_catalog_store"' in lib_source
    assert '"backup_dr_ledger_store"' in lib_source

    route_source = RUST_WRITE_ROUTES.read_text(encoding="utf-8")
    for required in (
        "/api/workspace/backup-catalog/:backup_id/pin",
        "/api/workspace/backups/:backup_id/scrub",
        "/api/workspace/backups/:backup_id/verify-unlock",
        "NATIVE_BACKUP_CATALOG_WRITE_NOT_OWNED",
        "NATIVE_BACKUP_DR_LEDGER_WRITE_NOT_OWNED",
        "crate::backup_commit::target_generation",
        "scrub_evidence",
    ):
        assert required in route_source

    unlock_source = RUST_UNLOCK_MOD.read_text(encoding="utf-8")
    for required in (
        "backup_crypto::decrypt_identity",
        "validate_frontend_envelope",
        "verify_control_metadata",
        "extract_component_archive",
        "verify_manifest_tree",
        "scrub_plaintext_file",
    ):
        assert required in unlock_source

"""Static parity checks for the native backup target-writer lease.

The Python oracle for the filesystem writer lease (``backup_writer_lease``) was retired
in Wave 2 and archived under the tag ``archive/python-oracle-<VERSION>``. Native behaviour
is pinned by the Rust unit and integration tests in
``rust/crates/deepseek-policy/src/backup_writer_lease.rs`` plus the frozen vectors under
``compat/native-runtime/``.

What remains here is a source-level contract check: the Rust lease keeps the default
lease lifetime and the operator-facing diagnostics that the retired Python oracle
defined (423 while another run holds the target, 409 on lease loss, fail-closed on a
corrupt or missing ``writer.json``).
"""

from __future__ import annotations

from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_LEASE_SRC = REPO_ROOT / "rust/crates/deepseek-policy/src/backup_writer_lease.rs"

# Default lease lifetime (seconds) that the retired Python oracle and the Rust lease shared.
TARGET_WRITER_LEASE_SECONDS = 300


def test_rust_backup_writer_lease_matches_retired_python_contract_symbols() -> None:
    source = RUST_LEASE_SRC.read_text(encoding="utf-8")
    assert f"pub const TARGET_WRITER_LEASE_SECONDS: i64 = {TARGET_WRITER_LEASE_SECONDS};" in source
    for required_message in (
        "Target writer is busy with another run",
        "Target writer is held by a newer or equal fencing token",
        "Target writer lease lost: writer.json is missing or unreadable",
        "Target writer lease lost to another writer",
        "Target writer lease expired",
        "unsupported-atomic-target",
    ):
        assert required_message in source

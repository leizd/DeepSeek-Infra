"""The S0 store cutover moves real state and can undo it.

These tests are the acceptance evidence for the S0 prerequisite. They exercise the
cutover tool against store directories laid out exactly as the ownership contract
declares them (``storePath``): the append-only catalog JSONL, the retention policy
files and the DR ledger SQLite database. The Python engine that used to write these
stores was retired in Wave 2 (archive tag ``archive/python-oracle-<VERSION>``), so the
fixtures are written directly in the store's on-disk format instead of through that
engine. Every path is inside ``tmp_path``; no production store is read or written.

What each test proves:

* export -> import reproduces the store byte-for-byte, including a SQLite
  database and a nested append-only JSONL;
* a tampered export and a changed source are both refused, so the integrity
  digest is load-bearing rather than decorative;
* import refuses a non-empty destination, which is what makes it a transfer of
  authority instead of a merge;
* rollback restores the exact pre-import state, so a wrong import is reversible;
* the ownership contract declares no Python writer entry point any more, and the
  writer gate agrees, which is the half of S0 that stops a stray writer during the
  transition;
* the Rust gateway's ``DECLARED_NATIVE_DATA_DOMAINS`` array length equals its
  element count (a compile error on this host is invisible locally otherwise).
"""

from __future__ import annotations

import ast
import json
import sqlite3
from pathlib import Path

import pytest

from scripts import native_store_writer_gate, native_workspace_store_cutover as cutover

ROOT = Path(__file__).resolve().parents[1]
OWNERSHIP = json.loads((ROOT / "release" / "native_runtime_ownership_v1.json").read_text(encoding="utf-8"))


def _declared(store_id: str) -> dict:
    for item in OWNERSHIP["domains"]:
        if item["id"] == store_id:
            return item
    raise AssertionError(store_id)


def _write_jsonl(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(json.dumps(row, sort_keys=True) + "\n" for row in rows), encoding="utf-8")


def _seed_catalog(root: Path) -> None:
    """Lay out the catalog store in the on-disk shape declared for `backup_catalog_store`.

    Primary: `.backup-catalog` (pinned set + governance events). Secondary: `.backups`
    (the hash-chained append-only `catalog-v1.jsonl`). The cutover tool copies bytes, so
    the content only has to be a faithful, non-empty layout.
    """
    chain_prev = "0" * 64
    rows = []
    for index, (backup_id, filename, size) in enumerate((("bk-a", "a.dsibackup", 10), ("bk-b", "b.dsibackup", 20))):
        row = {
            "schema": "catalog-v1",
            "sequence": index,
            "previousEntryHash": chain_prev,
            "backupId": backup_id,
            "filename": filename,
            "size": size,
            "createdAt": f"2026-11-09T00:0{index}:00Z",
            "events": [{"type": "receipt", "at": f"2026-11-09T00:0{index}:00Z"}],
        }
        if backup_id == "bk-a":
            row["pinned"] = True
        chain_prev = "e" * 64
        rows.append(row)
    _write_jsonl(root / ".backups" / "catalog" / "catalog-v1.jsonl", rows)
    _write_jsonl(
        root / ".backup-catalog" / "pinned.json",
        [{"backupId": "bk-a", "pinned": True, "at": "2026-11-09T00:00:30Z"}],
    )


def _seed_retention(root: Path) -> None:
    _write_jsonl(
        root / ".backup-retention" / "pol-1.json",
        [{"policyId": "pol-1", "minimumCopies": 2, "revision": 1}],
    )


_CAPACICY_SCHEMA = """
CREATE TABLE IF NOT EXISTS resilience_capacity_observations (
    observation_key TEXT PRIMARY KEY,
    target_id TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    used_bytes INTEGER NOT NULL,
    free_bytes INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL
);
"""


def _seed_sqlite_store(root: Path) -> list[Path]:
    """Create a real SQLite database with a rows-bearing schema.

    Creating the file directly keeps the artifact real - a WAL-mode SQLite database
    with rows - which is what the round trip has to carry, without depending on any
    module global to point it at ``tmp_path``.
    """
    directory = root / ".resilience-capacity"
    directory.mkdir(parents=True, exist_ok=True)
    database = directory / "capacity.sqlite3"
    connection = sqlite3.connect(str(database))
    try:
        connection.execute("PRAGMA journal_mode=WAL")
        connection.executescript(_CAPACICY_SCHEMA)
        connection.execute(
            "INSERT INTO resilience_capacity_observations"
            " (observation_key, target_id, observed_at, used_bytes, free_bytes, total_bytes)"
            " VALUES (?,?,?,?,?,?)",
            ("obs-1", "target-a", "2026-11-09T00:00:00Z", 10, 90, 100),
        )
        connection.commit()
    finally:
        connection.close()
    return [database]


def test_export_import_round_trip_reproduces_the_store(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    _seed_catalog(source)
    _seed_retention(source)
    before = cutover._inventory(source)
    assert before, "the seeded store must not be empty"

    manifest = tmp_path / "export.json"
    cutover.export_store("backup_catalog_store", source, manifest, transfer_id="t-1")

    destination = tmp_path / "destination"
    result = cutover.import_store(manifest, source, destination)

    assert result["entries"] == len(before)
    assert cutover._inventory(destination) == before
    for entry in before:
        if entry["kind"] != "file":
            continue
        assert (destination / entry["path"]).read_bytes() == (source / entry["path"]).read_bytes(), entry["path"]


def test_round_trip_preserves_a_sqlite_store(tmp_path: Path) -> None:
    """A SQLite store survives the transfer as a readable database."""
    source = tmp_path / "capacity"
    source.mkdir()
    databases = _seed_sqlite_store(source)

    manifest = tmp_path / "capacity-export.json"
    cutover.export_store("resilience_capacity_store", source, manifest, transfer_id="t-sql")
    destination = tmp_path / "capacity-copy"
    cutover.import_store(manifest, source, destination)

    copied = sorted(destination.rglob("*.sqlite3"))
    assert len(copied) == len(databases)
    for original, copy in zip(databases, copied, strict=True):
        assert copy.read_bytes() == original.read_bytes()

    # The copy must still be a queryable database, not just equal bytes.
    connection = sqlite3.connect(str(copied[0]))
    try:
        rows = connection.execute(
            "SELECT observation_key, target_id FROM resilience_capacity_observations"
        ).fetchall()
    finally:
        connection.close()
    assert rows == [("obs-1", "target-a")]


def test_verify_detects_a_tampered_export(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    _seed_catalog(source)
    manifest = tmp_path / "export.json"
    cutover.export_store("backup_catalog_store", source, manifest, transfer_id="t-2")
    assert cutover.verify_export(manifest, source)["entries"] > 0

    document = json.loads(manifest.read_text(encoding="utf-8"))
    document["entries"][0]["size"] += 1
    manifest.write_text(json.dumps(document), encoding="utf-8")
    with pytest.raises(cutover.CutoverError, match="digest"):
        cutover.verify_export(manifest, source)


def test_verify_detects_a_changed_source(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    _seed_catalog(source)
    manifest = tmp_path / "export.json"
    cutover.export_store("backup_catalog_store", source, manifest, transfer_id="t-3")

    (source / "extra.json").write_text("{}", encoding="utf-8")
    with pytest.raises(cutover.CutoverError, match="inventory"):
        cutover.verify_export(manifest, source)


def test_import_refuses_a_non_empty_destination(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    _seed_catalog(source)
    manifest = tmp_path / "export.json"
    cutover.export_store("backup_catalog_store", source, manifest, transfer_id="t-4")

    destination = tmp_path / "destination"
    destination.mkdir()
    (destination / "existing.json").write_text("{}\n", encoding="utf-8")
    with pytest.raises(cutover.CutoverError, match="already holds state"):
        cutover.import_store(manifest, source, destination)
    assert (destination / "existing.json").read_text(encoding="utf-8") == "{}\n"


def test_rollback_restores_the_pre_import_state(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    _seed_catalog(source)
    manifest = tmp_path / "export.json"
    cutover.export_store("backup_catalog_store", source, manifest, transfer_id="t-5")

    destination = tmp_path / "destination"
    destination.mkdir()
    previous = "{\"keep\": true}\n"
    (destination / "previous.json").write_text(previous, encoding="utf-8")
    pre_import = cutover._inventory(destination)

    snapshot = tmp_path / "snapshot"
    cutover.snapshot_store(destination, snapshot)

    # A real import has to start from an empty destination, so stage it aside.
    staged = tmp_path / "staged"
    cutover.import_store(manifest, source, staged)
    import shutil

    shutil.rmtree(destination)
    shutil.copytree(staged, destination)
    assert destination.joinpath("previous.json").exists() is False

    cutover.rollback_store(snapshot, destination)
    assert cutover._inventory(destination) == pre_import
    assert (destination / "previous.json").read_text(encoding="utf-8") == previous


def test_export_rejects_an_undeclared_store(tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    with pytest.raises(cutover.CutoverError, match="not declared"):
        cutover.export_store("memory_store", source, tmp_path / "e.json", transfer_id="t-6")


def test_every_declared_store_path_is_reported() -> None:
    stores = cutover.declared_stores()
    declared = {item["id"] for item in OWNERSHIP["domains"] if "storePath" in item}
    assert set(stores) == declared
    assert len(stores) >= 15
    for store_id, item in stores.items():
        assert item["storePath"]["primary"].startswith("."), store_id
        assert item["target_owner"] == "rust", store_id


def test_no_python_store_writer_remains_declared() -> None:
    """Every rust-owned store must declare zero Python writer entry points.

    Wave 2 retired the Python engine; a non-empty `writerEntryPoints` would name a
    module that no longer exists and the gate below would fail closed on it.
    Enforcement for these stores is the Rust native-store route refusal.
    """
    stores = [item for item in OWNERSHIP["domains"] if "storePath" in item]
    assert len(stores) >= 15
    for item in stores:
        assert item["writerEntryPoints"] == [], item["id"]
        assert item["gatedBy"] == "rustNativeStoreOwnership", item["id"]
    assert native_store_writer_gate._declared() == []


def test_writer_gate_check_passes_and_fails_closed_on_a_stale_declaration(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """`--check` reports nothing now, and a declaration naming a missing module is an error."""
    assert native_store_writer_gate.main(["--check"]) == 0

    stale = json.loads(json.dumps(OWNERSHIP))
    next(item for item in stale["domains"] if item["id"] == "backup_catalog_store")["writerEntryPoints"] = ["backup_catalog.append_receipt"]
    stale_path = tmp_path / "ownership.json"
    stale_path.write_text(json.dumps(stale), encoding="utf-8")
    monkeypatch.setattr(native_store_writer_gate, "OWNERSHIP_PATH", stale_path)
    assert native_store_writer_gate.main(["--check"]) == 1


def test_declared_native_data_domains_length_matches_its_elements() -> None:
    """A fixed-size Rust array whose declared length is wrong does not compile.

    That is obvious to rustc and invisible to every local gate on this host, where
    Cargo cannot build. It has cost a full CI round before: the array was widened from
    7 to 8 for `backup_catalog_store` while the element itself was left out, and 17
    jobs failed on one `E0308`. Counting the elements here turns a compile error into
    a test failure that runs anywhere.
    """
    import re

    root = Path(__file__).resolve().parents[1]
    source = (root / "rust/crates/deepseek-gateway/src/lib.rs").read_text(encoding="utf-8")
    match = re.search(
        r"DECLARED_NATIVE_DATA_DOMAINS: \[&str; (\d+)\] = \[(.*?)\n\];", source, re.S
    )
    assert match, "DECLARED_NATIVE_DATA_DOMAINS declaration not found"
    declared = int(match.group(1))
    elements = [
        line.strip().strip(",").strip('"')
        for line in match.group(2).splitlines()
        if re.fullmatch(r'\s*"[a-z_]+",', line)
    ]
    assert declared == len(elements), (
        f"declared length {declared} but {len(elements)} elements; "
        "this is an E0308 at compile time: " + ", ".join(elements)
    )
    # The catalog domain is the one that was added; keep it pinned.
    assert "backup_catalog_store" in elements
    # Every store the ownership contract lays out must be in that Rust array, so the
    # Rust refusal and the cutover inventory describe the same stores.
    rust_set = set(elements)
    for item in OWNERSHIP["domains"]:
        if "storePath" in item:
            assert item["id"] in rust_set, item["id"]


# Keep `ast` imported and used: the gate's AST helpers are still exercised by the
# frozen-name discovery, which must keep returning a set even with no declarations.
def test_frozen_names_discovery_still_reads_ast_names() -> None:
    frozen = native_store_writer_gate._frozen_names()
    assert isinstance(frozen, set)
    tree = ast.parse("def f(x):\n    return x\n")
    node = native_store_writer_gate._function_node(tree, "m.f")
    assert node.name == "f"
    assert native_store_writer_gate._existing_gate(node) is None
